//! 原生截图覆盖层（0.3.0「A 方案」）
//!
//! **完全不经过 WebView2**。为什么要重写：新建一个 WebView2 窗口从"可见"到"交出第一帧"
//! 本身要 ~600ms（0.2.3/0.2.4 实测，alpha 隐身 / disable-gpu / 关遮挡计算都改不动它），
//! 而 Snipaste 这类工具是按下快捷键就能框选、工具栏随即就在。要做到那个手感，只能自己画。
//!
//! 这一层负责：冻结画面 → 拖框 / 移动 / 拉伸 → 压暗 → 工具栏 → 各种标注 → 撤销重做。
//! 交付（复制 / 保存 / 贴图）不在这里做，只把"裁好的 PNG + 动作"还给调用方，
//! 由 `main.rs` 复用原来那套已跑通的交付链路（剪贴板 / 截图库 / 贴图窗口）。
//!
//! 约定：
//! - 坐标一律**物理像素**（窗口就是按虚拟桌面尺寸建的，客户区坐标即物理像素）；
//! - 所有绘制都直接画进那块 DIB（`mem` DC 选着它），最后一次 `UpdateLayeredWindow` 上屏；
//! - 每帧全量重绘（整屏 memcpy + 重放标注），2560×1440 实测每帧 4~8ms，
//!   拖框时够 60fps，而且撤销/重做只是改 `ops` 再重绘，不需要任何增量状态。
//! - **颜色一律从 `Ctx::pal` 取**（深/浅两套 `Palette`，由 `main.rs` 的 `UI_THEME` 传进来）。
//!   绘制函数里写死色值 = 另一个主题下必然错一处，且离屏预览只能测到一个主题。

use std::ffi::c_void;
use std::sync::Mutex;

use crate::screen;

type Hwnd = isize;
type Hdc = isize;
type Hgdiobj = isize;
type Hfont = isize;

const WS_POPUP: u32 = 0x8000_0000;
/* `WS_CHILD`（0x4000_0000）**故意不再定义**：文字输入框曾经是覆盖层的子窗口，
   而覆盖层走 `UpdateLayeredWindow(ULW_ALPHA)` 上屏，子窗口不会跟着合成 ——
   见「文本输入」那一节的说明。留个常量在这儿只会诱人再写回去。 */
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_EX_LAYERED: u32 = 0x0008_0000;
const WS_EX_TOPMOST: u32 = 0x0000_0008;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
/// **命中测试透明**：`WindowFromPoint` / 系统投递鼠标消息时跳过本窗。
///
/// ⚠️ **产生代码里已经没有地方挂它了**（长截图注入滚轮时临时挂它会让注入的那一记
/// **落空**，见 `long_scroll_target` 的 ⚠️ 段）。
/// 常量与它的取值留着有两个用处：① 讲清 `ChildWindowFromPoint` 为什么会跳过我们
/// 自己的浮层（见该函数的注释）；② 回归用例钉住它的取值不被手滑改错。
/// 真要用它之前先读一遍 `long_scroll_target` 那段真机对照实验。
/// ⚠️ 注意别误读成"删掉它就修好了长截图"：0.6.15 那样以为过，0.6.16 真机证伪 ——
/// 真正的原因是**注入前目标窗口没被激活**，删掉样式只是必要条件之一。
#[allow(dead_code)]
const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
/// `INPUT.type` 的取值之一（`SendInput` 的鼠标事件）。
const INPUT_MOUSE: u32 = 0;
/// `MOUSEINPUT.dwFlags`：`mouseData` 那一格会被解释成滚轮增量。
/// 一格 = `WHEEL_DELTA` = 120；**负数是向下**（与 `WM_MOUSEWHEEL` 同口径）。
const MOUSEEVENTF_WHEEL: u32 = 0x0800;
/// 选区框与把手**专用的紫**（0.6.15，owner 指定）。
///
/// 为什么不用 `pal.accent`：浅色主题的 accent 是实拍取色的 `#2080F0`（Windows 蓝），
/// 按主题走色的话浅色下就是蓝框 —— 而 owner 要的是"软件的紫色"。
/// 选区框是全屏浮层里唯一**跨在任意截图内容上**的东西，它跟着主题变色只会造成
/// "同一台机器换个主题，选区换了颜色"的困惑。
///
/// 取 `#8B5CF6`（深色主题的 `active`）：在浅灰/白底上够沉、在深色内容上也不糊，
/// 两套主题共用一个值。不要再改回 `pal.accent` —— `sel_handles_*` 那两条用例
/// 直接按这个常量断颜色。
const SEL_PURPLE: u32 = 0x8B5CF6;
/// 注入事件的**身份标记**（`MOUSEINPUT.dwExtraInfo`）—— `'LONG'`。
///
/// 为什么需要它：`SendInput` 只是把事件塞进输入队列，它要等我们这条 UI 线程
/// 从 `long_scroll` 里出来、回到消息循环才被派发。若系统里"悬停时滚动非活动窗口"
/// 被关掉（滚轮改投**焦点窗**，焦点窗正是我们的覆盖层），这一记会走完整的
/// `wheel_at` → 再滚一格 → 再注入 → **无限滚动链**：用户滚一下，页面自己滚到底。
///
/// 试过"注入后 N 毫秒内一律当回声吃掉"，**结论是这条路走不通**：回声要等整轮
/// 抓帧结束（`80 + 8×45 = 440ms`，含兜底一轮可达 900ms+），时间窗要么短到
/// 兜不住最该兜的那一档（页面滚得慢、每拍都在变），要么长到每次吞掉用户
/// 一秒多的真滚轮。`dwExtraInfo` 跟着事件一路走到 wndproc，**不受队列停留时间影响**，
/// 是这件事故障率最低的判据。
///
/// ⚠️ **只许比"精确等于本值"，绝不许判"非零"**：触摸/笔提升成鼠标的输入会带
/// `0xFF515700`（`MI_WP_SIGNATURE`），不少鼠标驱动也有自己的值 —— 判非零等于
/// 把用户的真滚轮永久吞掉，那比自滚更难查。
const INJECT_TAG: usize = 0x4C4F_4E47;
const ULW_ALPHA: u32 = 0x0000_0002;
const AC_SRC_OVER: u8 = 0x00;
const AC_SRC_ALPHA: u8 = 0x01;
const SW_SHOW: i32 = 5;
/// 隐藏窗口（`ShowWindow(hwnd, SW_HIDE)`）。
///
/// ⚠️ **长截图不再用它**。抓帧曾经是"藏整窗 → 抓 → 显回来"，那正是 owner 看到的
/// 闪烁：桌面裸露 → 显出来先贴旧的冻结帧 → `render()` 再换成新帧。
/// 现在改成在分层窗口自己的像素缓冲上打一个透明洞（`Ctx::long_hole_open`），
/// 窗口全程不藏。⚠️ 那个洞是 **BGRA 四字节全 0**，不是"只清 alpha"——
/// ULW 走预乘 alpha，只清 alpha 等于把原色又叠了一遍（网页白底 → 一片白）。
/// 常量留着是因为弹系统对话框那两处还写着
/// `ShowWindow(hwnd, 0 /* SW_HIDE */)` —— 别让人对着那个 0 猜是多少。
#[allow(dead_code)]
const SW_HIDE: i32 = 0;
/* `SetWindowPos` 的 z 序锚点与标志（置顶降级 / 恢复，见 `TopmostGuard`） */
const HWND_TOPMOST: isize = -1;
const HWND_NOTOPMOST: isize = -2;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOACTIVATE: u32 = 0x0010;
const TRANSPARENT: i32 = 1;const DT_CENTER: u32 = 0x0000_0001;
const DT_VCENTER: u32 = 0x0000_0004;
const DT_SINGLELINE: u32 = 0x0000_0020;
const DT_CALCRECT: u32 = 0x0000_0400; // 只量尺寸不画（气泡/提示面板靠它算宽）
const FW_NORMAL: i32 = 400;
const FW_BOLD: i32 = 700;

const WM_DESTROY: u32 = 0x0002;
const WM_PAINT: u32 = 0x000F;
const WM_KEYDOWN: u32 = 0x0100;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_TIMER: u32 = 0x0113;
/// 系统在每次鼠标移动/按键之后都会**先问一句"这里该用什么指针"**。
/// 覆盖层全程只有一种指针的根因就是：这条消息一直落到 `DefWindowProcW` 的默认分支，
/// 由窗口类那个 `hcursor = IDC_ARROW` 决定。
const WM_SETCURSOR: u32 = 0x0020;
/// `WM_SETCURSOR` 的 lParam 低字：命中测试码。只有客户区归我们管。
const HTCLIENT: usize = 1;

/* ---------------- 文字输入框（AM-0007 修 2） ----------------

   **EDIT 控件只认 `WM_CTLCOLOREDIT` 这条路上色**：`SetBkColor` / `SetTextColor`
   刷的是父窗口给的 DC，自己在外面设一遍没有任何效果。离开这条消息，
   EDIT 永远是"系统白底黑字无边框" —— 压在白色网页截图上就是**完全隐形**
   （owner：「看不到在哪里输入」）。 */
const WM_CTLCOLOREDIT: u32 = 0x0133;
/// 激活状态变化（wParam=0 = 整个程序被切走）。输入框开着时用它兜"失焦提交"。
const WM_ACTIVATEAPP: u32 = 0x001C;
/// `ES_AUTOHSCROLL`：长句不出框，横向滚动（老版就有，别丢）
const ES_AUTOHSCROLL: u32 = 0x0080;
/// 色键透明（owner：「截图中的文本输入不需要背景色块」）。
///
/// `LWA_COLORKEY` = 把**恰好等于键色**的像素抠成全透明：EDIT 仍由系统控件
/// 自己画字（IME / 插入符 / 选中都照旧），只是它那层不透明底不再上屏，
/// 字形直接浮在截图上。**不是**把 EDIT 换成自绘输入框 —— 那条路会拆掉 IME。
const LWA_COLORKEY: u32 = 0x0000_0001;
/// `SetWindowLongW` 的索引：窗口扩展样式（挂色键失败时把 `WS_EX_LAYERED` 摘掉）
const GWL_EXSTYLE: i32 = -20;
/// `EM_SETSEL`：把插入点摆到文本末尾，否则新建的 EDIT 光标不一定在可见处
const EM_SETSEL: u32 = 0x00B1;
/// "等键抬起再收输入框"的兜底时限（毫秒）。
///
/// 正常路径下 Esc 一松手（几毫秒）就由消息循环收尾；这个上限只防"抬起消息永远不来"
/// （远程桌面断连、键态丢失）把输入框挂成一个关不掉的隐形框。
const EDIT_CLOSE_PENDING_MAX_MS: u64 = 1200;

/* 系统指针 ID（`LoadCursorW(0, MAKEINTRESOURCE(id))`）。
   `IDC_ARROW` 与窗口类里那个 `hcursor` 是同一个值 —— 面板上一律交回系统箭头。 */
const IDC_ARROW: usize = 32512;
const IDC_IBEAM: usize = 32513;
const IDC_CROSS: usize = 32515;
const IDC_SIZENWSE: usize = 32642;
const IDC_SIZENESW: usize = 32643;
const IDC_SIZEWE: usize = 32644;
const IDC_SIZENS: usize = 32645;
const IDC_SIZEALL: usize = 32646;
/// `GetSystemMetrics` 的两条索引（光标尺寸，系统可能不是 32）
const SM_CXCURSOR: i32 = 13;
/// 一次提示的默认存活时间（插入失败那类"必须读完"的话）
const NOTICE_MS: u64 = 2600;
/// 滚轮调线宽那一句的生命周期：**短**。它是在确认"这一下滚到了什么"，
/// 900ms 后还没消失就会开始挡内容。
const WIDTH_NOTICE_MS: u64 = 900;

#[repr(C)]
#[derive(Default)]
struct RectPos {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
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
#[derive(Clone, Copy, Default)]
struct PointI {
    x: i32,
    y: i32,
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

/* ---------- `SendInput` 的载荷（长截图注入滚轮用） ----------

   手写 `#[repr(C)]` 而不是引 `windows-sys`/`winapi`：本文件全程零第三方依赖
   （其余 win32 调用也都是自己写的 `extern "system"`），引一个 crate 只为两个
   结构体不值当，而且会把"ABI 到底对不对"藏到别人的版本后面。

   ⚠️ **x64 下 `INPUT` 必须是 40 字节**：`type` (4) + 4 字节对齐填充 + `mi` (32)。
   `SendInput` 读 `cbSize` 决定每条事件多长，给错了它要么返回 0 要么按错位解析
   —— 后者更坏（可能注入出一个乱掉的鼠标事件）。所以：
   · `_pad` **显式写出来**（不靠编译器隐式补齐，免得哪天结构体顺序被动过就悄悄变长）；
   · `cbSize` 一律用 `std::mem::size_of::<Input>()`，**不写死 40**；
   · 另有一条单测 `long_input_struct_is_40_bytes_on_x64` 把这个尺寸钉住。 */
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // 测试构建里 `long_scroll_target` 是空壳，字段"没人读"
struct MouseInput {
    /// 绝对坐标（只有 `MOUSEEVENTF_ABSOLUTE` 时才用；滚轮事件填 0）
    dx: i32,
    dy: i32,
    /// 滚轮增量放这里：一格 = `-120`（负数 = 向下，与 `WM_MOUSEWHEEL` 同口径）
    mouse_data: u32,
    /// `MOUSEEVENTF_WHEEL` 等标志位
    flags: u32,
    /// 事件时间戳（0 = 由系统填）
    time: u32,
    /// `ULONG_PTR`：x64 下 8 字节，所以 `MouseInput` 在 x64 上是 32 字节
    extra_info: usize,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // 同 `MouseInput`：只有真注入那一支读得到
struct Input {
    /// `INPUT_MOUSE` / `INPUT_KEYBOARD` / `INPUT_HARDWARE`
    type_: u32,
    /// 显式 4 字节填充：把后面的 `mi` 顶到 8 字节边界上（C 侧的隐式补齐）
    _pad: u32,
    /// `INPUT` 是个 union（鼠标 / 键盘 / 硬件），这里只需要鼠标那一支
    mi: MouseInput,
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
    fn GetMessageW(m: *mut Msg, h: Hwnd, min: u32, max: u32) -> i32;
    fn TranslateMessage(m: *const Msg) -> i32;
    fn DispatchMessageW(m: *const Msg) -> isize;
    fn PostQuitMessage(code: i32);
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
        key: u32,
        blend: *const BlendFunction,
        flags: u32,
    ) -> i32;
    fn SetCapture(h: Hwnd) -> Hwnd;
    fn ReleaseCapture() -> i32;
    /* 文字输入框的色键透明（owner：「不需要背景色块」）。
       配套用法在 `Ctx::start_text`：`WS_EX_LAYERED` 在 `CreateWindowExW` 里给，
       色键在这儿挂。失败的兜底也必须成对 —— 只加 `WS_EX_LAYERED` 不挂属性的
       窗口**根本不上屏**，会比"有块底色"更糟。 */
    fn SetLayeredWindowAttributes(h: Hwnd, key: u32, alpha: u8, flags: u32) -> i32;
    fn SetWindowLongW(h: Hwnd, idx: i32, val: isize) -> isize;
    fn SetForegroundWindow(h: Hwnd) -> i32;
    /// 模拟一次按键。只用来在 `SetForegroundWindow` 前"按一下 Alt"骗过前台锁
    /// （系统会认为用户即将切换窗口，于是临时放行；按完立刻松开）。
    fn keybd_event(vk: u8, scan: u8, flags: u32, extra: usize);
    /// 当前**前台**窗口（长截图注入滚轮前要知道"现在是谁"，注入完还要还给它）。
    /// 只在 `long_scroll_target` 那一支（`cfg(not(test))`）用得到。
    #[allow(dead_code)]
    fn GetForegroundWindow() -> Hwnd;
    /// 把本线程挂到别的线程的**输入队列**上（`attach = 1` 挂 / `0` 解）。
    ///
    /// 唯一用途：`SetForegroundWindow` 有"前台锁"——只对**当前拥有前台的进程**
    /// 放行。长截图刚把前台让给目标窗口、紧接着又要收回覆盖层，系统会直接拒绝；
    /// 挂到目标线程的输入队列上，系统就把两个线程当同一个输入上下文，放行。
    /// **必须成对解挂**，否则两个线程永远共享键盘状态（`Esc` 会串味）。
    /// 只在 `long_scroll_target` 那一支（`cfg(not(test))`）用得到。
    #[allow(dead_code)]
    fn AttachThreadInput(id_attach: u32, id_attach_to: u32, attach: i32) -> i32;
    fn SetFocus(h: Hwnd) -> Hwnd;
    fn GetKeyState(vk: i32) -> i16;
    fn LoadCursorW(inst: isize, name: *const u16) -> isize;
    fn GetAsyncKeyState(vk: i32) -> i16;
    fn SendMessageW(h: Hwnd, m: u32, w: usize, l: isize) -> isize;
    fn SetTimer(h: Hwnd, id: usize, ms: u32, f: usize) -> usize;
    fn KillTimer(h: Hwnd, id: usize) -> i32;
    fn ScreenToClient(h: Hwnd, p: *mut PointI) -> i32;
    /* ---- 窗口识别（0.5.x 取色器 + 窗口截图） ----
       覆盖层是整屏 topmost 的，`WindowFromPoint` 只会命中它自己；
       所以拿到本进程的句柄之后还要沿 z 序往下走（见 `pick_window_hwnd`）。 */
    fn WindowFromPoint(p: PointI) -> Hwnd;
    fn GetAncestor(h: Hwnd, flags: u32) -> Hwnd;
    fn GetTopWindow(h: Hwnd) -> Hwnd;
    fn GetWindow(h: Hwnd, cmd: u32) -> Hwnd;
    fn IsWindowVisible(h: Hwnd) -> i32;
    fn IsIconic(h: Hwnd) -> i32;
    fn GetWindowThreadProcessId(h: Hwnd, pid: *mut u32) -> u32;
    fn GetClassNameW(h: Hwnd, buf: *mut u16, n: i32) -> i32;
    fn GetCursorPos(p: *mut PointI) -> i32;
}

/* ---------- 光标（AM-0006 补回） ----------

   早前重构把这几条声明当"死代码"删了，结果覆盖层全程是系统默认箭头 ——
   截图时光标不是十字，用户根本分不清"这一下是框选还是点窗口"。

   为什么用 `SetCursor` 而不是给窗口类换 `hcursor`：类只有一个光标，
   而这里的指针要跟着**工具 + 悬停位置**变（选区把手是四向箭头、文字是工字、
   铅笔是自定义小笔……）。`WM_SETCURSOR` 是系统唯一认可的决定点。 */
#[link(name = "user32")]
extern "system" {
    fn SetCursor(h: isize) -> isize;
    fn GetSystemMetrics(i: i32) -> i32;
    /* ---------- 插入符（owner ②：要主程序搜索框那条 1px 细线） ----------

       `CreateCaret(hwnd, NULL, 1, h)` 是系统给出的**唯一**"把插入符定宽到 1px"
       的入口。EDIT 自己建的插入符宽度跟系统设置走（高 DPI 下 1 逻辑像素
       = 2~3 物理像素），况且它建在**色键透明的分层窗**上，观感就是"一块发虚的方块"。
       这里在西文控件建好、拿到焦点之后**重新建一次**，把宽高定死。 */
    fn CreateCaret(h: Hwnd, bmp: isize, w: i32, h2: i32) -> i32;
    fn ShowCaret(h: Hwnd) -> i32;
    /* ---------- 置顶窗口降级（owner ①：截图时贴图窗也要跟着变灰） ----------

       覆盖层本身是 topmost，但**"谁在上面"由 z 序决定**，而贴图窗自己也是
       `always_on_top`。截图期间把本进程的 topmost 浮窗统一降到 topmost 之下，
       就能保证"覆盖层画的像素 = 用户看到的像素"（贴图窗不再是一块亮斑）；
       会话结束（交付 / 取消 / panic）必须逐张恢复，见 `TopmostGuard`。 */
    fn GetWindowLongW(h: Hwnd, idx: i32) -> isize;
    fn SetWindowPos(h: Hwnd, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    /* ⚠️ 签名必须与 `main.rs` 里那份**逐字一致**（`extern "system" fn`，不是
       `Option<unsafe extern "system" fn>`）：同一个符号两处声明不一样时 rustc 只报一句
       `redeclared with a different signature` 的警告，ABI 恰好相同所以能跑 ——
       但下一个人改一处就会变成真 UB。回调用的是**安全** fn 指针（内部自己包 unsafe）。 */
    fn EnumWindows(cb: extern "system" fn(isize, isize) -> i32, p: isize) -> i32;
    /* 长截图要把"这一滚"交给底下那个窗口。**用 Post 不用 Send**：
       `SendMessage` 是跨进程同步调用 —— 对方要是卡住，我们这条正握着 `CTX` 锁的
       UI 线程就跟着卡住（截图覆盖层当场冻住）。`PostMessage` 只投递，不等。
       下面这两个（外加 `Sleep` / `SW_HIDE`）只在真抓帧那一支用到，而那一支在
       `cfg(test)` 下被编掉 —— 所以测试构建里它们"没人用"，加 allow 消噪。 */
    #[allow(dead_code)]
    fn PostMessageW(h: Hwnd, m: u32, w: usize, l: isize) -> i32;
    /* ---------- 滚轮"真实注入"（长截图主路径） ----------

       Chromium / Electron / VS Code 收到 `WM_MOUSEWHEEL` 时会**忽略 lParam 里的坐标**，
       改调 `GetCursorPos()` 问"光标现在在哪、该滚哪个子控件"。而我们的光标此刻
       可能停在工具栏上（甚至选区外），于是它滚的不是选区里的内容 ——
       这就是「长截图滚动的时候还是没滚动成功」。真注入没有这个自由度：
       我们把光标**搬到**选区中心，系统问出来的答案就是那个点。

       这三条只在真注入那一支（`long_scroll_target` / `long_post_scroll`，
       都是 `cfg(not(test))`）用到；测试构建里"没人用"，加 allow 消噪。 */
    /// 把光标搬到绝对屏幕坐标。失败（被 UIPI / 别的桌面会话挡掉）返回 0。
    #[allow(dead_code)]
    fn SetCursorPos(x: i32, y: i32) -> i32;
    /// 往**系统输入队列**里塞事件（和真鼠标走同一条路，所以容器认）。
    /// 返回**成功注入的条数**（0 = 一条都没进去，常见原因是被 UIPI 挡了）。
    #[allow(dead_code)]
    fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
    /// 和 `ChildWindowFromPoint` 的区别：它会跳过 `WS_EX_TRANSPARENT` 的子窗口，
    /// 正是我们想要的（我们自己的窗口不该被当成"内容层"）。
    /// `pt` 是**父窗客户区坐标**，不是屏幕坐标 —— 调用点必须先 `ScreenToClient`。
    #[allow(dead_code)]
    fn RealChildWindowFromPoint(parent: Hwnd, pt: PointI) -> Hwnd;
    /// 取"当前这条消息"的 `dwExtraInfo`。**这是识别注入回声的唯一可靠判据**
    /// （见 `INJECT_TAG` 的注释：时间窗在抓帧时长面前必然失效）。
    /// 从队列派发的消息拿到的是事件自带的值；同步 `SendMessage` 进来的才是
    /// 线程当前值 —— 而 `WM_MOUSEWHEEL` 只从队列来，对我们没有歧义。
    fn GetMessageExtraInfo() -> isize;
    /// 只给单测用：把**本线程**的 extra info 设成指定值，好让直接调用的
    /// `wnd_proc` 读到它（真机上这一步由 `SendInput` 的 `dwExtraInfo` 完成）。
    #[allow(dead_code)]
    fn SetMessageExtraInfo(v: isize) -> isize;
}

#[link(name = "kernel32")]
extern "system" {
    /// 长截图抓帧的时序全在这里：等目标窗口重绘、等平滑滚动停稳
    /// —— 见 `Ctx::long_grab_stable`。只有那一支（`cfg(not(test))`）用得到，
    /// 测试构建里加 allow 消噪。
    #[allow(dead_code)]
    fn Sleep(ms: u32);
    fn GetCurrentProcessId() -> u32;
    /// **当前线程** id（不是进程 id）。给 `AttachThreadInput` 用：它要的是两个线程，
    /// 而 `SetForegroundWindow` 那条路只认线程级的输入状态。
    /// 只在 `long_scroll_target` 那一支（`cfg(not(test))`）用得到。
    #[allow(dead_code)]
    fn GetCurrentThreadId() -> u32;
}

/* `CreateCursor` 造**单色**光标：两张 1bpp 掩码（AND / XOR），热点自己给。
   比 `CreateIconIndirect` 少一整套 `ICONINFO` + 两张位图句柄，够用且不泄漏。 */
#[link(name = "gdi32")]
extern "system" {
    fn CreateCursor(
        inst: isize,
        xhot: i32,
        yhot: i32,
        w: i32,
        h: i32,
        and_plane: *const u8,
        xor_plane: *const u8,
    ) -> isize;
}

/* ---------- 这里以前是 `comdlg32!ChooseColorW` 的 extern + `CHOOSECOLORW` ----------

   老做法：点二级条那颗「当前色」色块 → `ReleaseCapture` + `SW_HIDE` 藏掉整个覆盖层 →
   弹 Windows 的系统取色器（阻塞模态框）→ 选完 `SW_SHOW` 回来。窗口一藏一显、焦点
   两次跳变，owner 的原话是「很割裂，体验感不好」。

   现在这条路整段删掉了：取色器改成**在截图界面里内嵌一块面板**
   （`draw_color_panel` / `color_panel_layout`），一次窗口跳变都没有，
   也没有"阻塞住 `CTX` 锁"的隐患。所以这里不再需要 `#[repr(C)]` 结构、extern、
   以及 `CC_*` 那三个 flags —— 本文件不再依赖 comdlg32。

   ⚠ 别把 `pick_color_pending` 那套"藏窗口 → 弹框 → 显窗口"的纪律当通用模板抄回来：
   它与 `insert_image_pending` 唯一的共同点只是"都要弹一个阻塞的东西"，
   而内嵌面板根本不阻塞，也就没有这个问题。 */

/* DWM 真实边框（含阴影外的可见边界）。`GetWindowRect` 会把不可见的 8px
   resize 边框也算进去，截出来四周多一圈桌面 —— 取色/截窗都该用 DWM 这一版。 */
#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetWindowAttribute(h: Hwnd, attr: u32, out: *mut c_void, size: u32) -> i32;
}

extern "system" {
    fn CreateCompatibleDC(dc: Hdc) -> Hdc;
    fn DeleteDC(dc: Hdc) -> i32;
    fn CreateDIBSection(
        dc: Hdc,
        bi: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: isize,
        offset: u32,
    ) -> isize;
    fn SelectObject(dc: Hdc, o: Hgdiobj) -> Hgdiobj;
    fn DeleteObject(o: Hgdiobj) -> i32;
    fn SetBkMode(dc: Hdc, mode: i32) -> i32;
    fn SetTextColor(dc: Hdc, c: u32) -> u32;
    /* AM-0007 修 2：EDIT 的底与字**只能**在 `WM_CTLCOLOREDIT` 里设，
       所以这两个 API 必须能调（`SetTextColor` 上面已经有了）。 */
    fn SetBkColor(dc: Hdc, c: u32) -> u32;
    fn CreateSolidBrush(c: u32) -> isize;
    fn CreateFontW(
        h: i32,
        w: i32,
        esc: i32,
        ori: i32,
        weight: i32,
        italic: u32,
        ul: u32,
        so: u32,
        cs: u32,
        op: u32,
        cp: u32,
        q: u32,
        pf: u32,
        face: *const u16,
    ) -> Hfont;
    fn DrawTextW(dc: Hdc, s: *const u16, n: i32, r: *mut RectPos, fmt: u32) -> i32;
    fn GetWindowTextW(h: Hwnd, buf: *mut u16, n: i32) -> i32;
    fn GetWindowTextLengthW(h: Hwnd) -> i32;
}

#[repr(C)]
struct Msg {
    hwnd: isize,
    message: u32,
    w: usize,
    l: isize,
    time: u32,
    pt: Point,
}

/* ---------------- 模型 ---------------- */

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Select,
    Rect,
    Ellipse,
    Line,
    Arrow,
    Pen,
    Marker,
    Mosaic,
    /// 高斯模糊（Snipaste 的那个）
    Blur,
    Text,
    /// 序号标记（1、2、3…点一下就放一个）
    Number,
    Eraser,
    /* ---- 0.4.19 起补齐参考稿 `screenshot-toolbar-v2` 的五个工具 ---- */
    /// 引线气泡：对话泡泡 + 引线尖，可在里面写字
    Callout,
    /// 色块遮挡：整块实心盖住，最直接的"藏信息"
    Block,
    /// 贴纸：点击落一个图案（先用内置几种表情/符号）
    Sticker,
    /// 勾选图章
    Check,
    /// 叉号图章
    Cross,
    /// 插入图片：选一张本地图贴到选区内
    Image,
}

/* ---------------- 工具栏模型（Snipaste 2.11.3 一比一：15 格平铺 + 二级选项条） ----------------

   这一版把 0.4.23 的"5 个折叠组 + 悬停托盘 + 常驻属性胶囊"整套拆掉，改成
   Snipaste 2.11.3 实测的样子（`.workbuddy/s-bar.png` / `m0.png` / `r2c-*.png`）：

   · 主条 **15 格平铺**，无分组、无托盘、无属性胶囊；
   · 点中某个绘图工具后，主条**左对齐正下方**展开一条**二级选项条**，
     内容随工具切换（形状/箭头/铅笔/荧光笔/马赛克/文字/橡皮擦各不相同）；
   · 颜色从主条移到二级条右侧（当前色大色块 + 2×10 色板）；
   · 线宽不再有胶囊，改为**鼠标滚轮**（`WM_MOUSEWHEEL`）。

   为什么拆掉托盘：托盘要维护 `open` / `hover_due` / 开延迟 / 关延迟四个状态，
   而它要解决的"17 个工位放不下"问题，Snipaste 是用"工具 / 选项分层"解决的 ——
   分层之后状态更少，所以这里是**减法**。

   两条与旧版一致的纪律：
   ① 布局**只算一次**（`bar_layout` / `subbar_layout`），绘制与命中读同一份矩形；
   ② 命中顺序固定：二级条 → 主条 → 选区把手 → 选区内。 */

/// 主条的一格
#[derive(Clone, Copy, PartialEq, Debug)]
enum BarKind {
    Tool(Tool),
    Sep,
    Act(&'static str),
}

/// 主条 16 格。前 15 格顺序照实拍，一个不差：
/// 形状 · 箭头 · 铅笔 · 荧光笔 · 马赛克 · 文字 · 橡皮擦 ｜ 撤销 · 重做 ｜
/// 取消 · 贴图 · 保存 · 复制 · **更多**
///
/// 注意"形状"格：它画的是**当前形状**（`Ctx::shape` = 矩形 / 椭圆），点它 = 用当前形状。
/// 这是 Snipaste 的行为 —— 第一格是"形状工具"，具体是矩形还是椭圆由二级条决定。
///
/// `Tool::Select` 不占格：它是"没有工具"的默认态（拖动 = 新建/移动选区）。
/// 回到它的办法是**再点一次已经选中的那个工具格**（见 `pick_tool`）——
/// 否则用户一旦点了铅笔就再也挪不动选区了（旧版靠 Select 常驻解决）。
///
/// 第 16 格「更多」（`Act("more")`）是本轮唯一加的格子：序号 / 引线气泡 /
/// 色块遮挡 / 贴纸 / 勾 / 叉 / 插入图片 + **长截图** 这 8 **行**（0.6.11 是 8 个工具，
/// 0.6.12 起第 8 行换成长截图命令，见 `MORE_ITEMS`），功能、快捷键、绘制都齐全，
/// 只是被"一比一 Snipaste"砍掉了入口 —— 收进面板，见 `MORE_ITEMS` / `more_layout`。
const BAR: [BarKind; 16] = [
    BarKind::Tool(Tool::Rect),
    BarKind::Tool(Tool::Arrow),
    BarKind::Tool(Tool::Pen),
    BarKind::Tool(Tool::Marker),
    /* 马赛克与高斯模糊合成一格，形态由二级条的"马赛克格"按钮切（`Ctx::mosaic_blur`） */
    BarKind::Tool(Tool::Mosaic),
    BarKind::Tool(Tool::Text),
    BarKind::Tool(Tool::Eraser),
    BarKind::Sep,
    BarKind::Act("undo"),
    BarKind::Act("redo"),
    BarKind::Sep,
    BarKind::Act("cancel"),
    BarKind::Act("pin"),
    BarKind::Act("save"),
    /* 复制格：左 26px = 复制到剪贴板，右 14px = 展开输出菜单（悬停时才出现 ▾）。
       实拍里这一格没有 ▾，所以常态**不画**，只在悬停时画 —— 见 `draw_bar`。 */
    BarKind::Act("copy"),
    BarKind::Act("more"),
];

/// **长截图期间**主条上该出现的格子（owner：「不能在长截图的工具都隐藏起来，
/// 只显示可以在长截图状态下可以用的工具」）。
///
/// 为什么是这 5 格：长截图模式里鼠标是**被钩子独吞**的（见 `mouse_hook`），
/// 标注（形状/箭头/铅笔/荧光笔/马赛克/文字/橡皮）**不参与交付**（拼的是抓到的
/// 屏幕像素），撤销/重做对应的也是标注 —— 它们在那儿一格都点不动、点了也没意义，
/// 留着只会让人以为坏了。留下来的只有"对这张长图本身"能做的事：
/// `longdone`（结束滚动，回到普通截图）/ 贴图 / 保存 / 复制。
const LONG_BAR: [BarKind; 5] = [
    BarKind::Act("longdone"),
    BarKind::Sep,
    BarKind::Act("pin"),
    BarKind::Act("save"),
    BarKind::Act("copy"),
];

/* ---------------- 二级选项条（Snipaste 的"第二行"） ----------------

   一条二级条 = 一串"格子"，格子种类见 `SubKind`。每格的宽度是**从实拍图上量出来的**
   （`.workbuddy/r2c-*.png` 的像素坐标除以缩放比），所以下面这些数字别随便取整。

   统一版式（实拍实测，物理像素 @125% DPI）：
   · 条高 40，与主条同高；左对齐主条；与主条之间留 4px（两条各有 1px 描边 + 2px 空）；
   · 第一格永远是"笔尖预览"（蓝底 + 白圆点，直径 ∝ 线宽）；文字工具没有这一格；
   · 最后一格是"当前色 + 2×10 色板"，只有用得到颜色的工具才有；
   · 整条宽度**随内容变**（不是撑满主条）：形状 370、铅笔 241、箭头 344、橡皮 80… */

/// 二级条里的一格
#[derive(Clone, Copy, PartialEq, Debug)]
enum SubKind {
    /// 笔尖 / 大小预览：蓝底 + 白圆点，半径随线宽
    Tip,
    /// 1px 竖分隔
    Sep,
    /// 填充开关（棋盘格图标）。橡皮擦那一格是"大小"（同一颗图标，语义随工具）
    Fill,
    /// 形状切换（矩形 / 椭圆），选中态 = 蓝底白图标
    Shape(Tool),
    /// 箭头样式（0 = 实心箭头 + ▾ 下拉，1 = 第二种样式）
    ArrowStyle(u8),
    /// 马赛克格 / 高斯模糊 切换（右上角红点 = 当前形态）
    MosaicCell,
    /// 强度滑块（1~10）
    Slider,
    /// 数值（马赛克强度 6 / 文字字号 4）
    Value,
    Bold,
    Italic,
    /// 字号按钮（画一个 A）
    SizeA,
    /// 字体族下拉
    Font,
    /// 字号下拉
    FontSize,
    /// 当前色大色块（右下角彩虹三角 = 内嵌取色面板的入口）
    Swatch,
    /// 2 行 × 10 列色板（整块一格，格内再分小格）
    Palette,
}

/// `[复制|▾]` 的右段展开项（原型 §6.5）：(文案, 键位, 交付动作, 图标)
///
/// **AM-0004 从 3 行变 4 行**（本轮唯一的功能性改动，owner 指令 4）：
/// · 第 2 行**新增**「保存到截图库　`Ctrl+S`」——菜单里以前根本没有这一项，
///   而 `Ctrl+S` 一直是它；用户照着菜单按，按出来的是另一个动作（现存缺陷）；
/// · 第 3 行「另存为 PNG」的键帽由 `Ctrl+S` 改成 **`Ctrl+Shift+S`** ——
///   这是**让菜单追上代码**（`WM_KEYDOWN` 的 `0x53 if ctrl && shift` 早就存在），
///   不是新增行为；`WM_KEYDOWN` 一行都不用动。
/// · 行序为什么这么排：`Ctrl+S` 是更常用的那个动作，主对主在前；而且「另存为」正好
///   落在**第 3 个位置（y=71）**，这样 `first_three_rows_keep_the_old_offsets` 里
///   5/38/71 三个外部事实仍然能证明"位置公式没动、只换了内容"。
const MENU_ITEMS: [(&str, &str, &str, &str); 4] = [
    ("复制到剪贴板", "Ctrl+C", "copy", "copy"),
    ("保存到截图库", "Ctrl+S", "save", "save"),
    ("另存为 PNG", "Ctrl+Shift+S", "saveas", "saveas"),
    ("贴到桌面", "Ctrl+P", "peek", "pin"),
];

/// 菜单条目高度 / 条目间距（原型 `.split__tray .menu-item{height:32px}` + `gap:1px`）
const MENU_ITEM_H: i32 = 32;
const MENU_GAP: i32 = 1;

/* ---------------- 「加到灵感板」（AM-0003） ----------------

   本变更**只加一条去向**。「存到素材库」已按 owner 裁决 1 整条砍掉（与既有 `save` 逐项
   同义，见设计 §3.3.1），所以这里**没有** `ACTION_TO_LIBRARY`，`Ctrl+L` 也不占用（留空）。

   菜单结构：`MENU_ITEMS` **保持 3 项原样**（含第 2 项那处既有的键位误标 —— 只记录不修），
   之后追加 1 条分隔线 + 1 个二级入口。为什么不并进 `MENU_ITEMS`：那个数组的每一项
   都对应"一行动作"，表达不了分隔线与二级；并进去就得改老 3 行的 y 公式，
   而"老行位置一动都不动"是本次的硬约束（AC-02）。 */

/// 分隔线高度（菜单里的第 4 个位置）
const MENU_SEP_H: i32 = 9;

/// 菜单末尾那一条：二级入口。`(文案, 键位, 动作种类, 图标)`
///
/// 键帽写 `Ctrl+B` —— 与 `WM_KEYDOWN` 的 `0x42 if ctrl` 分支**必须同一次改动里成对出现**
/// （坑 #46：菜单写着某颗键、代码里没人接，用户按了只会觉得"这软件坏了"）。
const MENU_TAIL: [(&str, &str, &str, &str); 1] = [("加到灵感板", "Ctrl+B", "board", "board")];

/// 二级面板固定宽（与右键菜单 `.ctx-menu` 的 208 宽同一手感，这里取 200）
const SUB_W: i32 = 200;

/// 交付动作常量。`main.rs` 的 `am_snip_finish` 用它当 `match` 的模式 ——
/// 于是"两边字符串不一致"在**编译期**就不成立（D-2 从纪律变成机制，不引依赖）。
pub const ACTION_TO_BOARD: &str = "board";

/// 一行菜单项的 y 偏移（相对菜单左上角）。**与旧公式逐字相同**：
/// 旧版是 `y + 5 + i * (MENU_ITEM_H + MENU_GAP)`，一行不改地搬过来 ——
/// 前 3 行的位置因此与改动前逐像素相等（单测钉死这条）。
fn menu_item_dy(i: usize) -> i32 {
    5 + i as i32 * (MENU_ITEM_H + MENU_GAP)
}

/// 分隔线的 y 偏移 = 紧跟在**全部动作行**之后（吃掉最后一个 gap 的位置）。
/// AM-0004：`menu_item_dy(3)` → `menu_item_dy(MENU_ITEMS.len())` —— 行数变了它自己跟着走。
fn menu_sep_dy() -> i32 {
    menu_item_dy(MENU_ITEMS.len())
}

/// 二级入口（第 5 个位置）的 y 偏移 = 分隔线底部
fn menu_tail_dy() -> i32 {
    menu_sep_dy() + MENU_SEP_H
}

/// 菜单总高 = 上内距 10 + n 行 + n 个间隙 + 分隔线 + 尾部 1 行（n = 动作行数）。
///
/// 历史：3 行时 108（8→ 不含分隔），AM-0003 加尾部后 150，AM-0004 四行后 **183**。
/// 等价写法（设计 §5.4 的第二条路）：`menu_tail_dy() + MENU_ITEM_H + 5`。
///
/// 为什么要单独算：屏幕下半部分框选时，150px 已经必须翻转到工具栏上方，183px 更是 ——
/// 出屏翻转在 `menu_layout` 里，与这里同源。
fn menu_total_h() -> i32 {
    let n = MENU_ITEMS.len() as i32;
    10 + n * MENU_ITEM_H + n * MENU_GAP + MENU_SEP_H + MENU_ITEM_H
}

/// 命中：`rel`（相对菜单顶的 y）落在第几个位置。返回的是**位置下标**（0..MENU_ROWS），
/// 分隔线与 1px 间隙一律 `None`（点缝不触发）。绘制与命中**共用这一个函数**，
/// 所以不会出现"能画不能点 / 点中错行"（#49/#50 的形态）。
fn menu_row_at(rel: i32) -> Option<usize> {
    /* AM-0004：行数不再写死，全部跟随 `MENU_ITEMS.len()` —— "加一行忘了改命中"
       （能画不能点，#49/#50）从此在结构上不可能发生。 */
    debug_assert!(MENU_ITEMS.len() >= 2, "菜单至少要两行");
    for i in 0..MENU_ITEMS.len() {
        let y0 = menu_item_dy(i);
        if rel >= y0 && rel < y0 + MENU_ITEM_H {
            return Some(i);
        }
    }
    let sep = menu_sep_dy();
    if rel >= sep && rel < sep + MENU_SEP_H {
        return None; // 分隔线本身不可点
    }
    let tail = menu_tail_dy();
    if rel >= tail && rel < tail + MENU_ITEM_H {
        /* 尾部的**位置下标** = n + 1（n = 动作行数，中间还夹着一个分隔线位置）。
           4 行 → 5；3 行时是 4（AM-0003）。 */
        return Some(MENU_ITEMS.len() + 1);
    }
    None
}

/// 二级面板的高度：`10 + n*H + (n-1)*GAP`（n ≥ 1；n = 0 时退化成 0，表示"不该画"）
fn sub_h(n: usize) -> i32 {
    if n == 0 {
        return 0;
    }
    let n = n as i32;
    10 + n * MENU_ITEM_H + (n - 1) * MENU_GAP
}

/// 二级面板里第 `i` 行的 y 偏移（与 `draw_sub` / `sub_hit` 同源）
fn sub_row_dy(i: usize) -> i32 {
    5 + i as i32 * (MENU_ITEM_H + MENU_GAP)
}

/* ---------------- 交付目标（只列活着的板） ---------------- */

/// 一块**当前开着**的灵感板（「加到灵感板」二级列表的一项）。
///
/// 只有板：`library` 半边随那条去向一起删掉了（设计 §3.4）。所以这里**没有** `libs`，
/// 也不需要 `TargetKind` 枚举 —— 板种类由 key 前缀 `tag:` / `coll:` / `snap:` 直接判出。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct SnipTarget {
    /// 板 key：`tag:<标签>` / `coll:<id>` / `snap:<id>`
    pub key: String,
    /// 显示名（标签名 / 分组名 / 快照名；查不到时是「分组 #N」这种如实编号）
    pub label: String,
}

/// `snip_begin` 采集一次、塞进 `Ctx.targets`（覆盖层是纯 Win32 消息循环，中途没法再问后端）
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct SnipTargets {
    pub boards: Vec<SnipTarget>,
}

impl SnipTargets {
    /// 二级列表里要显示的第 `i` 行（越界 = None）
    fn get(&self, i: usize) -> Option<&SnipTarget> {
        self.boards.get(i)
    }

    /// 单键 `Ctrl+B` 的目标：**label 序号最大的那块活板**（= 最近打开的那块）。
    ///
    /// 单键必须"零选择"，否则等于替用户决定 —— 而"最近打开"是唯一不需要问用户的确定答案。
    /// 列表本身已经按打开顺序倒序排过（见 `main.rs::deliver_targets`），所以取第 0 项。
    fn latest(&self) -> Option<&SnipTarget> {
        self.boards.first()
    }
}

/* ---------------- 二级条色板（2 行 × 10 列 = Snipaste 实拍的 20 色） ----------------

   色值是从 `.workbuddy/m0.png` 的色板格中心**逐格取出来的**（不是"看着像"的近似），
   顺序也照实拍：上排深色、下排浅色。

   为什么是这 20 个：Snipaste 用的就是这套（Windows 画图的老 20 色）——
   换一套"更现代的调色板"就不再是"一比一复刻"了。 */
const PALETTE: [u32; 20] = [
    /* 上排：黑 灰 深红 红 橙 黄 绿 青 蓝 紫 */
    0x000000, 0x7F7F7F, 0x880015, 0xED1C24, 0xFF7F27, 0xFFF200, 0x22B14C, 0x00A2E8, 0x3F48CC,
    0xA349A4,
    /* 下排：白 浅灰 棕 粉 浅黄 米 浅绿 浅蓝 蓝灰 浅紫 */
    0xFFFFFF, 0xC3C3C3, 0xB97A57, 0xFFAEC9, 0xFFC90E, 0xEFE4B0, 0xB5E61D, 0x99D9EA, 0x7092BE,
    0xC8BFE7,
];

/// 色板小格的几何（实拍：格 14×14、间距 2 → 步长 16；10 列 2 行 = 158×30）
const PAL_CELL: i32 = 14;
const PAL_GAP: i32 = 2;
const PAL_COLS: i32 = 10;
const PAL_W: i32 = PAL_COLS * (PAL_CELL + PAL_GAP) - PAL_GAP;
const PAL_H: i32 = 2 * (PAL_CELL + PAL_GAP) - PAL_GAP;

/* ---------------- 内嵌色板 + 取色器面板（AM-C1） ----------------

   为什么不再弹系统取色器：点一下当前色就**整屏隐藏 → 弹对话框 → 选完再闪回来**，
   两次窗口跳变 + 两次焦点跳变，owner 说的"割裂"就是它。而且那个对话框的色域控件
   尺寸固定、画风和这套 GDI 浮层完全不是一回事，接在二级条上像贴了一张别的软件的图。
   所以这里自己画：SV 方块 + 色相条 + 当前色 / hex + 20 色预设格，全在覆盖层里完成。

   版式（卡片底仍走 `bar_plate(…, 8)`，与 `draw_drop` / `draw_more` 同一套语汇）：
     ┌ 内距 8 ─────────────────────┐
     │ SV 方块 176×104             │  横轴 s = 0→1，纵轴 v = 1→0
     │ 色相条 176×12               │  0→359 逐像素，两端连续（0 与 360 同色）
     │ ■24×24  #RRGGBB             │
     │ 预设格 2×10 = 158×30（居中）│  格距复用主色板（PAL_CELL / PAL_GAP）
     └ 内距 8 ─────────────────────┘  */
const CP_PAD: i32 = 8;
const CP_GAP: i32 = 6;
const CP_SV_W: i32 = 176;
const CP_SV_H: i32 = 104;
const CP_HUE_H: i32 = 12;
/// 底部那颗"当前色"小色块的边长
const CP_SW: i32 = 24;
/// 面板总宽 = SV 方块宽 + 左右内距
const CP_W: i32 = CP_SV_W + CP_PAD * 2;
/// 面板总高 = 上下内距 + SV + 色相条 + 当前色行 + 预设格 + 三条缝 = 204
const CP_H: i32 = CP_PAD * 2 + CP_SV_H + CP_HUE_H + CP_SW + PAL_H + CP_GAP * 3;

/// 取色面板里可拖的两维。**按下那一刻就定死**，拖动过程中不再改主意 ——
/// 否则鼠标从方块划到色相条上，一次拖拽会同时改两样东西。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ColorPart {
    /// 饱和度 / 明度方块
    Sv,
    /// 色相条
    Hue,
}

/// 面板内各块的矩形（**相对面板左上角**）。
///
/// 绘制（`draw_color_panel`）与命中（`color_part_at` / `color_preset_at`）读同一份 ——
/// 两处各算一次的话，"看着点到了、值跳到别处"就是必然（与 `subbar_items` 同一条纪律）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ColorGeom {
    sv: [i32; 4],
    hue: [i32; 4],
    /// 当前色小色块
    swatch: [i32; 4],
    /// `#RRGGBB` 文本的框
    hex: [i32; 4],
    /// 2 行 × 10 列的预设格
    palette: [i32; 4],
}

impl ColorGeom {
    /// 相对版式。纯常量运算 —— 所以"面板高度够不够放下所有块"能被单测直接断言。
    fn rel() -> Self {
        let sv = [CP_PAD, CP_PAD, CP_SV_W, CP_SV_H];
        let hue_y = CP_PAD + CP_SV_H + CP_GAP;
        let hue = [CP_PAD, hue_y, CP_SV_W, CP_HUE_H];
        let row_y = hue_y + CP_HUE_H + CP_GAP;
        let swatch = [CP_PAD, row_y, CP_SW, CP_SW];
        /* hex 文本吃掉当前色右边剩下的宽度（右边界与 SV 方块齐平） */
        let hex = [CP_PAD + CP_SW + 8, row_y, CP_SV_W - CP_SW - 8, CP_SW];
        let pal_y = row_y + CP_SW + CP_GAP;
        /* 158 宽的预设格放进 176 里：左边留 (176-158)/2 = 9，居中 */
        let palette = [CP_PAD + (CP_SV_W - PAL_W) / 2, pal_y, PAL_W, PAL_H];
        Self {
            sv,
            hue,
            swatch,
            hex,
            palette,
        }
    }

    /// 换成覆盖层坐标
    fn at(self, panel: [i32; 4]) -> Self {
        let o = |r: [i32; 4]| [panel[0] + r[0], panel[1] + r[1], r[2], r[3]];
        Self {
            sv: o(self.sv),
            hue: o(self.hue),
            swatch: o(self.swatch),
            hex: o(self.hex),
            palette: o(self.palette),
        }
    }
}

/// HSV → RGB 的**浮点版**（各通道 0..255，未取整）。`h ∈ [0,360)`、`s/v ∈ [0,1]`。
///
/// 单独留一个浮点版是为了两件事：`draw_color_panel` 每帧要算约两万次（取整三次纯属白扔），
/// 以及单测能比对"取整前的值"而不是各自四舍五入后的整数。
fn hsv_rgb_f(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    /* 色相是**环**：-30 / 390 都要落回 [0,360)，否则下面 `hp as i32` 会落到非法分支 */
    let h = ((h % 360.0) + 360.0) % 360.0;
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let hp = h / 60.0;
    /* `x` 是六个扇区里那条"往回走"的斜边（标准 HSV→RGB 的中间量） */
    let x = c * (1.0 - ((hp % 2.0) - 1.0).abs());
    let (r, g, b) = match hp as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    /* m 是"抬底"量：v 决定整体亮度，c = v*s 决定彩色成分 */
    let m = v - c;
    ((r + m) * 255.0, (g + m) * 255.0, (b + m) * 255.0)
}

/// HSV → `0xRRGGBB`（与 `Ctx::color` / `PALETTE` 同一套字节序）
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> u32 {
    let (r, g, b) = hsv_rgb_f(h, s, v);
    let q = |f: f32| f.round().clamp(0.0, 255.0) as u32;
    (q(r) << 16) | (q(g) << 8) | q(b)
}

/// `0xRRGGBB` → `(h, s, v)`
///
/// ⚠ 它在 **s = 0（灰）/ v = 0（黑）** 时给不出色相（分母为 0），只能回 0 = 红。
/// 所以面板开着的时候**不能**每帧从 `self.color` 反算 —— 那会让"把明度拖到底再拖回来"
/// 变成"色相自己跳回红色"（回弹）。真源是 `Ctx::color_hsv`，见它的注释。
fn rgb_to_hsv(c: u32) -> (f32, f32, f32) {
    let r = ((c >> 16) & 0xFF) as f32 / 255.0;
    let g = ((c >> 8) & 0xFF) as f32 / 255.0;
    let b = (c & 0xFF) as f32 / 255.0;
    let mx = r.max(g).max(b);
    let mn = r.min(g).min(b);
    let d = mx - mn;
    let h = if d <= 1e-6 {
        0.0
    } else if mx == r {
        /* `rem_euclid` 而不是 `%`：g < b 时 (g-b)/d 是负的，`%` 会给出负色相 */
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if mx == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = if mx <= 1e-6 { 0.0 } else { d / mx };
    (h, s, mx)
}

/// SV 方块里的落点 → `(s, v)`。**落在方块外一律夹取**（clamp）——
/// 这是取色器的常规手感：按住拖出方块之后继续拖，值走到端点停住，而不是中断。
///
/// 坐标定义（也是单测的断言口径）：**横轴 s = 0→1（左 → 右）、纵轴 v = 1→0（上 → 下）**。
/// 于是四角分别是：左上 = 白 (0,1)、右上 = 纯色相 (1,1)、左下 = 黑 (0,0)、右下 = 黑 (1,0)。
/// 左半边不是"没有颜色"而是"没有饱和度"，所以底色是白到黑的灰阶。
fn sv_at(r: [i32; 4], x: i32, y: i32) -> (f32, f32) {
    let w = (r[2] - 1).max(1) as f32;
    let h = (r[3] - 1).max(1) as f32;
    let s = ((x - r[0]) as f32 / w).clamp(0.0, 1.0);
    let v = 1.0 - ((y - r[1]) as f32 / h).clamp(0.0, 1.0);
    (s, v)
}

/// 色相条里的落点 → 色相（0..=359）。同样夹取。
///
/// 右端给 **359** 而不是 360：色带就是按 `t * 359` 逐像素填的，取值必须与填色
/// 用同一套映射，否则拖到最右边标记会跳出条外一格。
fn hue_at(r: [i32; 4], x: i32) -> f32 {
    let w = (r[2] - 1).max(1) as f32;
    (((x - r[0]) as f32 / w).clamp(0.0, 1.0) * 359.0).min(359.0)
}

/// 线宽范围（滚轮 / `[` `]` 连续调，单位物理像素）
const W_MIN: i32 = 1;
const W_MAX: i32 = 24;

/* ---------- 「档位 → 生效笔宽」的两条换算（滚轮的手感全在这两个函数里） ---------- */

/// 橡皮擦半径的档位端点（`on_mouse` 里 5 → 11 → 17 → 23 循环）。
const ERASER_R_MIN: i32 = 5;
const ERASER_R_MAX: i32 = 23;

/// 画笔（马赛克 / 模糊）半径 = 档位 + 8：这两个工具要"一开始就有一片"，细了没意义。
fn brush_w(width: i32) -> i32 {
    width.clamp(W_MIN, W_MAX) + 8
}

/// 荧光笔的生效笔画宽度 = 档位 × 2 + 6（档位 1..24 → 8..54）。
///
/// **别再改回 `width + 8`**：那样一档只加 1px（3% 变化），而荧光笔是半透明的，
/// owner 的原话就是"没法用滚轮控制粗细"。×2 之后一档 2px，滚两下肉眼就能分出来。
fn marker_w(width: i32) -> i32 {
    width.clamp(W_MIN, W_MAX) * 2 + 6
}

/* ---------------- 荧光笔的半透明（AM-0008） ----------------

   owner 的原话：「将记号笔改为荧光笔，功能有半透的效果，和现实中的一样。」
   即：粗线不再是不透明色块，而是**压上去还能看见底下的内容**的那层薄色。 */

/// 荧光笔的不透明度（0.40 ≈ 现实荧光笔压在纸上那一层）。
///
/// **半透明只在「绘制那一刻」混掉，绝不写进 `bits` 的 alpha。** 两个理由都是硬的：
/// ① `bits` 是 ULW 上屏用的缓冲 —— 那里留 alpha < 255，覆盖层会变成"那块透出桌面"，
///    用户看到的不是"荧光笔画在截图上"，而是"屏幕上挖了个洞"；
/// ② 交付（`crop_png` / `long_png`）**直接读 `bits`** —— 带 alpha 的 PNG 贴到别处
///    会和背景二次混合，颜色全不对。
/// 所以 `bits` 永远是不透明的最终结果，半透明是"混出来"的（见 `blend_over`）。
const MARKER_ALPHA: f32 = 0.40;

/// 全局默认标注色（红）：箭头 / 形状 / 文字 / 序号都用它。
///
/// **不要为了荧光笔改这个值** —— 它同时是好几个工具的默认色，改它等于把它们一起换掉。
const DEFAULT_INK: u32 = 0xF5222D;

/// 荧光笔的默认墨色（荧光黄）。
///
/// 只在"用户还没自己挑过色"（当前色仍是 `DEFAULT_INK`）时由 `Ctx::set_tool` 切过去 ——
/// 抢用户自己选的色比"默认不是黄的"更意外，而改全局默认色会连累箭头/形状。
const MARKER_INK: u32 = 0xFFE94A;

/// 荧光笔的一次「压在底上」：把 `ink` 以不透明度 `a` 混到已有像素 `dst` 上。
///
/// 字节序与 `bits` 一致（B, G, R, A）；**结果 alpha 恒为 255**（见 `MARKER_ALPHA` 的注释）。
/// 纯函数、无副作用，所以能直接单测：
/// · `a == 0` → 原像素（alpha 也会被顶成 255）；`a == 1` → 就是 `ink`；
/// · `a == 0.5` → 两个通道值的中点（四舍五入）。
///
/// `dst` 可能是底图，也可能是**之前涂过的荧光笔** —— 所以同一处涂两遍会更深，
/// 这正是真实荧光笔的叠色行为，**不要**做"同色去重"。
fn blend_over(dst: [u8; 4], ink: [u8; 4], a: f32) -> [u8; 4] {
    let k = a.clamp(0.0, 1.0);
    /* 四舍五入而不是截断：截断会让"涂两遍"在小差值通道上凑不出变化
       （下面的 `two_coats_are_deeper` 用例就是在钉这个） */
    let ch = |d: u8, i: u8| -> u8 { (d as f32 * (1.0 - k) + i as f32 * k).round() as u8 };
    [
        ch(dst[0], ink[0]),
        ch(dst[1], ink[1]),
        ch(dst[2], ink[2]),
        /* 恒 255：荧光笔不许把任何像素写成半透明（导出/上屏都读这一份） */
        255,
    ]
}

/// 二级条「笔尖」格里的圆点直径：把 `eff` 从 `[lo, hi]` 归一化到 **4..18**（格宽限制）。
///
/// 老写法 `(eff * 2).clamp(4, 18)` 是"按 2 倍画、超了就夹住"——只要 `eff >= 9`
/// 就永远 18，荧光笔 / 马赛克 / 橡皮擦**整条区间里都没有一档会动**。
/// 归一化之后每个工具的每一档都会变，圆点才当得起"笔尖预览"。
fn tip_dot(eff: i32, lo: i32, hi: i32) -> i32 {
    let (lo, hi) = (lo.min(hi), hi.max(lo));
    let span = hi - lo;
    if span <= 0 {
        /* 区间退化（理论上不会发生）：给中间值，至少别返回 0 让圆点消失 */
        return 11;
    }
    4 + ((eff.clamp(lo, hi) - lo) * 14) / span
}

/* ---------------- 文字字号（真下拉，8 档） ----------------

   数值框里显示的是**档位数字**（Snipaste 就是 4 / 6 / 8 / 12 …这种），不是像素；
   实际像素高由 `text_px(sel)` 换算：档位 4 → 32px（与 0.4.x 写死的 28 接近）。

   为什么用"档位表 + 下标"而不是直接存像素：下拉列表里要显示一串**固定候选**，
   直接存像素的话，用户滚轮微调过之后再打开列表，"当前项"就落不到任何一格上。 */
const TEXT_SIZES: [i32; 8] = [4, 6, 8, 12, 16, 20, 24, 32];
/// 默认档位下标（= 数值框里的 4，与实拍一致）
const TEXT_SEL_DEF: usize = 0;

/// 档位下标 → 实际像素高
fn text_px(sel: usize) -> i32 {
    8 + TEXT_SIZES[sel.min(TEXT_SIZES.len() - 1)] * 6
}

/* ---------------- 二级条上的下拉浮层（字体 / 字号共用） ----------------

   实拍里这两个框都带 ▾，点开是一竖列候选。两个列表的**版式逐字相同**，
   所以只做一套：`DropKind` 只决定"取哪份候选、回写哪个字段"。

   与主菜单（`draw_menu`）的关系：同一套卡片底（`bar_plate`）、同一种行高节奏，
   但更窄更矮 —— 它贴在二级条下面，撑太开会盖住选区内容。 */
const DROP_W: i32 = 208;
const DROP_ITEM_H: i32 = 28;
const DROP_PAD: i32 = 6;

/// 下拉的总高（n 个候选项）
fn drop_h(n: usize) -> i32 {
    DROP_PAD * 2 + n as i32 * DROP_ITEM_H
}

/// 打开中的是哪一个下拉
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DropKind {
    Font,
    Size,
}

/// 字体族下拉的候选。第一个是 Snipaste 实拍里显示的那一个，其余三个是
/// 这台机器上必然存在的中文字体（Win7 起就有），最后一个等宽给代码截图用。
const FONTS: [&str; 5] = [
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "SimSun",
    "SimHei",
    "Consolas",
];



/* ---------------- 工具栏配色（v2.1 设计稿：深浅双主题） ----------------

   为什么必须收成结构化的 `Palette`，而不是几个散落的 const：

   ① 覆盖层浮在**任意**内容之上 —— 深色面板落在深色代码/深色桌面上会糊掉，
      白面板落在白底文档上同样会糊掉。所以边界策略按主题**反转**：
      深色靠亮边（`#3a3a37`）勾轮廓，浅色靠深外沿（`#b9b9b0`）+ 柔影把白面板拽出来；
   ② 工具栏与左下角快捷键面板必须是同一套色 —— 两处各写一份常量，迟早有一处忘改。

   色值全部取自主界面 `tokens.css` 的纸墨体系，不引入新色（设计稿 §04 / §06）。
   像素直绘没有 alpha 合成层，所以"选中底"直接取 accent 实色，不做半透明叠色。 */
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Palette {
    /// 面板底
    bg: u32,
    /// 面板内描边：深色里当"亮边"，浅色里比外沿浅一档
    edge: u32,
    /// 最外 1px 硬轮廓：深色纯黑、浅色中灰
    edge_out: u32,
    /// 图标墨色（比 `--ui-fg` 柔和一档）
    icon: u32,
    sep: u32,
    hover: u32,
    /// **按下底**（AM-0004 新增）：鼠标按住那一格时的底色。
    ///
    /// 为什么必须有第三个档：现状只有 `active`（选中）与 `hover`（悬停），
    /// 按下去的画面**和悬停一模一样** —— 用户无法确认"这一下按到了没有"。
    /// 它排在 `hover` **之前**生效（按下去时不该还显示悬停底，否则两态同色 = 判不出）。
    press: u32,
    /// 强调色实色（分裂按钮底、调色板选中环）
    active: u32,
    /// 强调色（选中工具的图标色 / 16% 底色 / 34% 内环）
    accent: u32,
    danger: u32,
    /// 键帽底 / 描边
    key_bg: u32,
    key_edge: u32,
    /// 第二级文字（说明 / 气泡里的键名）
    text2: u32,
    /// 第三级文字（次级说明）
    text3: u32,
    /// **主条 / 二级条的 1px 描边**（Snipaste 实测：浅色主题下是 #2080F0 的蓝边）。
    ///
    /// 为什么不复用 `edge`：`edge` 是菜单 / 提示面板 / 快捷键卡片的描边（灰），
    /// 而工具栏在 Snipaste 里是**蓝边**。两者混用会让菜单也变蓝边 —— 那不是实拍的样子。
    bar_edge: u32,
    /// 选中格的图标墨色（选中格是实心强调色底，图标只能白）
    sel_ink: u32,
}

impl Palette {
    const fn dark() -> Self {
        Self {
            /* AM-0004（方案 B）：底再压深一档 —— 深色下面板要"沉下去"，让截图内容更抢眼 */
            bg: 0x1A1A18,
            /* 内描边提亮一档（3A3A37 → 46463F）：48px 的条比 56px 更扁，
               同样的边在窄条上会被柔影吃掉，提亮后边界才立得住 */
            edge: 0x46463F,
            edge_out: 0x000000,
            icon: 0xE6E6E2,
            /* AM-0004：分隔线**降一档**（3F3F3B → 302F2C）。
               现状 3F3F3B 比悬停底 2A2A27 亮 21 级 —— 分隔线比"可点状态"还抢眼是反的。
               降到 302F2C 后只比悬停底亮 10 级（≈4% 亮度），层级回到正确顺序。
               注意：PRD 原文要求"比悬停底弱"，严格说 30 > 26 仍略亮；按 PRD 给的数值实现，
               并把"不得抢过悬停底"作为预览观察项（设计 §3.1 注 / AC-07 ②）。 */
            sep: 0x302F2C,
            hover: 0x262622,
            /* 按下底：比悬停底**再深一档**才分得出来（按下去是"压进去"，不是"亮起来"） */
            press: 0x22221F,
            active: 0x8B5CF6,
            accent: 0xA78BFA,
            danger: 0xE05A4A,
            key_bg: 0x2E2E2B,
            key_edge: 0x4A4A46,
            text2: 0xA0A09A,
            text3: 0x6F6F69,
            /* 深色下没有实拍可依（Snipaste 的深色条没抓到），沿用旧版内描边一档亮边 */
            bar_edge: 0x46463F,
            sel_ink: 0xFFFFFF,
        }
    }

    const fn light() -> Self {
        Self {
            /* 实拍：工具栏底 #F2F2F2（不是纯白）。纯白压在白色文档上会"看不见边界"，
               Snipaste 用 f2 这一档灰把卡片从白底里拽出来。 */
            bg: 0xF2F2F2,
            /* 内描边加深一档（E2E2DD → D4D4CC）：白卡压白文档时全靠它勾出边界 */
            edge: 0xD4D4CC,
            /* 最外 1px 从中灰压到更深的中灰（B9B9B0 → 9B9B95）：AC-09 的"白卡压白底不能糊" */
            edge_out: 0x9B9B95,
            /* 图标墨：实拍取色 = (50,50,50) */
            icon: 0x323232,
            /* 分隔线：实拍是一条 (208,208,208) 的 1px 竖线 */
            sep: 0xD0D0D0,
            /* 悬停底比底再压一档（浅色里"悬停"= 压灰一档，Snipaste 同款手感） */
            hover: 0xE4E4E4,
            /* 按下底：比悬停底再压一档，才与悬停分得开 */
            press: 0xD8D8D8,
            /* 实拍：选中格是 #2080F0 实心蓝 + 白图标 */
            active: 0x2080F0,
            accent: 0x2080F0,
            danger: 0xD0021B,
            key_bg: 0xF1F1ED,
            key_edge: 0xD4D4CC,
            text2: 0x6B6B64,
            /* text3 保持 96968F：PRD 的 9B9B95 实测对比度更低（2.79:1 vs 2.98:1），
               而这一档正是"置灰行 / 键帽字"，往淡改是退步（设计 §2.1） */
            text3: 0x96968F,
            /* 实拍：工具栏的 1px 描边是 #2080F0 */
            bar_edge: 0x2080F0,
            sel_ink: 0xFFFFFF,
        }
    }

    /// 0=未知 / 1=浅 / 2=深（`main.rs::UI_THEME` 的口径）。未知按出厂深色走。
    const fn from_code(code: u8) -> Self {
        if code == 1 {
            Self::light()
        } else {
            Self::dark()
        }
    }
}

/* ---------------- 工具栏尺寸（Snipaste 2.11.3 实拍逐格量出来的） ----------------

   量法：`.workbuddy/s-bar.png` 是 125% DPI 下的全屏截图（2560×1600 物理像素），
   把工具栏区域按像素扫出来，逐个图标求连通域中心，得到：
   · 条内高 **40**（物理像素），内容顶端 / 底端各 0 —— 格子撑满整条高度；
   · 单格宽 **40**（13 个格子），分隔槽 **5**（里面画 1px 竖线）；
   · 总宽 = 13×40 + 2×5 = **530**（实拍 1020..1549 = 530，逐像素吻合）；
   · 第一个格子的左边界就是内容左边界（**没有左右内距**）——
     实拍里蓝色选中格的左边界紧贴描边内侧，留内距会差出 10px。

   **`BTN_W` 是绘制与命中共用的步长**（`bar_item_x` / `bar_hit` 都靠它算），
   改的时候必须一起改：只改绘制不改命中，用户看到的就是"点上去没反应"，
   而这类偏差在离屏预览里完全看不出来。 */
const BTN_W: i32 = 40;
/// 分隔槽宽度：槽里画 1px 竖线，两边各留 2px —— 实拍 1300..1304
const SEP_W: i32 = 5;
/// 条内高（内容高度；1px 描边画在这块矩形**外面**，见 `snip_plate`）
const BAR_H: i32 = 40;
/// Snipaste 的卡片圆角很小（实拍约 3px），不是本软件主界面的 8/12
const BAR_RADIUS: i32 = 3;
/// 格的圆角：选中格是**直角满格**（实拍里蓝块是方的），悬停底才用 3
const BTN_RADIUS: i32 = 3;
/// 二级条与主条的间距（实拍：主条内容底 876 → 二级条内容顶 881，中间 4px 含两条描边）
const SUB_DY: i32 = 4;
/// 二级条内高（与主条同高）
const SUB_H: i32 = 40;

/// **画边中点把手**所需的最小边长（宽、高各自判）。
///
/// 把手是 9×9 的方块（`draw_sel` 里白圈那一圈），压在边上时占中心 ±4px。
/// 一条 10×40 的窄条：四个角各占掉 9px，左右中点再各占 9px —— 两串把手就叠成
/// 一条连续的紫带，"八个把手"反而退化成"一条花边"，比只画四个角更难认。
///
/// 24 的来历：角把手占 `[0, 4]` 与 `[h-4, h]`，中点占 `[h/2-4, h/2+4]`。
/// 要让它们**至少隔 4px 空白**，最小 `h` 需满足 `h/2 - 4 - 4 >= 4` → `h >= 24`；
/// 同时 24 也刚好是 `handle_hit` 里热区半径 `6.min(sw/4)` 开始等于 6 的那一档
/// （≥24 才不再收缩），所以"画得出 8 个"和"点得准 8 个"是同一个门槛 —— 不会出现
/// "看得见却点不到"或"点得到却看不见"。
///
/// 角把手**不受这个门槛限制**：它是"这块存在"的唯一视觉锚点，8×8 时也必须看得见。
const SEL_HANDLE_MIN_SIDE: i32 = 24;

/// 相邻两项之间的间距
///
/// Snipaste 是"格子挨着格子"（实拍里 13 个格子的中心严格等距 40），
/// 所以默认 0 —— 旧版那套"组间 10、属性内 4"的间距规则随托盘一起删掉了。
fn bar_gap(_prev: BarKind, _cur: BarKind) -> i32 {
    0
}

fn bar_w(k: BarKind) -> i32 {
    match k {
        BarKind::Sep => SEP_W,
        _ => BTN_W,
    }
}

/// 单个工具的名字与快捷键（悬停气泡用）
fn tool_label(t: Tool) -> (&'static str, &'static str) {
    match t {
        Tool::Select => ("选择", "框选 / 移动选区"),
        Tool::Rect => ("矩形", "R"),
        Tool::Ellipse => ("椭圆", "E"),
        Tool::Line => ("直线", "L"),
        Tool::Arrow => ("箭头", "A"),
        Tool::Pen => ("铅笔", "P"),
        Tool::Marker => ("荧光笔", "H"),
        Tool::Mosaic => ("马赛克", "M"),
        Tool::Blur => ("高斯模糊", "B"),
        Tool::Number => ("序号", "N"),
        Tool::Text => ("文字", "T"),
        Tool::Eraser => ("橡皮擦", "X"),
        Tool::Callout => ("引线气泡", "K"),
        Tool::Block => ("色块遮挡", "G"),
        Tool::Sticker => ("贴纸", "S"),
        Tool::Check => ("勾选图章", "X"),
        Tool::Cross => ("叉号图章", "Z"),
        Tool::Image => ("插入图片", "I"),
    }
}

fn bar_label(k: BarKind) -> (&'static str, &'static str) {
    match k {
        BarKind::Tool(t) => tool_label(t),
        BarKind::Act(a) => match a {
            "undo" => ("撤销", "Ctrl+Z"),
            "redo" => ("重做", "Ctrl+Y"),
            "cancel" => ("取消", "Esc"),
            "pin" => ("贴图", "Ctrl+P"),
            "save" => ("保存到截图库", "Ctrl+S"),
            /* 「更多」格里没有快捷键可写，写清楚里面有什么（draw_tip 的 key 槽
               本来就承担"补充说明"的职责，见形状格的「二级条可切形状」） */
            "more" => ("更多工具", "直线 · 序号 · 气泡 · 色块 · 贴纸 · 勾 · 叉 · 图片"),
            /* 长截图专用格：只出现在 `LONG_BAR`。键位写「Esc」—— 与提示条
               「Esc 结束」同一句话，两个入口一个说法。 */
            "longdone" => ("结束长截图", "Esc · 中键直接贴图"),
            _ => ("复制到剪贴板", "Ctrl+C · 右侧 ▾ 更多输出"),
        },
        BarKind::Sep => ("", ""),
    }
}

/* ---------------- 「更多」格 + 扩展工具面板 ----------------

   这 8 **行**（0.6.11 是 8 个工具，0.6.12 起第 8 行是长截图命令）的功能、快捷键、
   绘制全都还在（`Tool` 枚举、`WM_KEYDOWN` 的字母键、`icon_px` 的图标映射），
   只是被"一比一 Snipaste"砍掉了主条入口 ——
   主条 15 格放不下第 8 个绘图工具，这是当初做减法的原因。
   现在用第 16 格「更多」把它们收进一个小面板：点格 = `more_apply`（工具走 `pick_tool`、
   命令走自己的动作）+ 关面板，
   与二级条/下拉共用同一套"布局算一次、绘制与命中同源"的纪律。 */

/// 「更多」面板里的一行。
///
/// 0.6.12（owner ③⑤）起面板里**混了两类东西**：
/// · `Tool(_)` —— 一个绘图工具（点它 = 切工具 + 关面板）；
/// · `LongShot` —— 一个**模式**（点它 = 进长截图），不是工具、不进 `Ctx::tool`。
///
/// 为什么不用 `Option<Tool>` 硬塞：模式与工具的语义完全不同（一个是"画什么"，
/// 一个是"整场会话怎么走"），混进 `Tool` 枚举会让 `make_op` / `icon_px` /
/// `uses_width` 这些逐一变出"它其实不是工具"的分支。
#[derive(Clone, Copy, PartialEq, Debug)]
enum MoreItem {
    Tool(Tool),
    /// 长截图（⑤）：点它进入滚动拼接模式
    LongShot,
}

/// 「更多」面板里的 8 行，顺序就是用户拍板的顺序：
/// 序号(N) / 引线气泡(K) / 色块(G) / 贴纸(S) / 勾(X) / 叉(Z) / 插入图片(I) / **长截图**。
///
/// **0.6.12 的变更（owner ③）**：`Tool::Line` 从面板里**移除** ——
/// owner 的原话是「更多里面的直线就不需要了，这里可以自定义头尾」：
/// 箭头工具现在两头都能选「无」，`无 + 无` 就是直线，面板里再放一条直线入口
/// 就是同一件事两个入口。`Tool::Line` 的枚举 / 绘制 / `L` 快捷键**全部保留**
/// （它仍然是"两头都无的箭头"），只是面板里不再出现。
/// 第 8 行空出来的位置给了「长截图」（⑤）——**行数仍是 8**，
/// `more_layout` / `more_hit` / `draw_more` 三处同源，不存在"画 8 行只命中 7 行"。
const MORE_ITEMS: [MoreItem; 8] = [
    MoreItem::Tool(Tool::Number),
    MoreItem::Tool(Tool::Callout),
    MoreItem::Tool(Tool::Block),
    MoreItem::Tool(Tool::Sticker),
    MoreItem::Tool(Tool::Check),
    MoreItem::Tool(Tool::Cross),
    MoreItem::Tool(Tool::Image),
    MoreItem::LongShot,
];

/// 面板宽：装得下最长的标签（「色块遮挡」4 字 × 13px）+ 图标 + 键帽还有余量
const PANEL_W: i32 = 176;
/// 一行的高度（图标 20px 居中 + 上下呼吸）
const PANEL_ITEM_H: i32 = 30;
/// 面板内距（上/下）
const PANEL_PAD: i32 = 6;

/* ---------------- 线头 / 线尾样式（owner ③） ----------------

   owner：「绿色框住的部分应该是可以控制线条头部和尾部是箭头还是圆头还是什么
   （更多里面的直线就不需要了，这里可以自定义头尾）」

   所以「箭头」这一个工具的二级条上那**两格**不再是"两种箭头"，而是
   **头（起点）/ 尾（终点）各自一个循环按钮**，每点一下在这四档里轮换。

   命名对齐用户的话：**头 = 起点（p0）**、**尾 = 终点（p1）**。
   默认 `头 = 无`、`尾 = 箭头` —— 与 0.6.11 画出来的样子**逐像素一致**
   （那时就是"一条线 + 终点一个三角"），主条的视觉承诺不破。 */
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum EndStyle {
    /// 什么都不画（两头都选它 = 一条直线）
    None,
    /// 实心三角箭头（0.6.11 一直是它）
    Arrow,
    /// 圆头：端点一个实心圆，半径 ∝ 线宽
    Round,
    /// 平头：端点一条**垂直于线身**的短横杠（长短 ∝ 线宽），
    /// 与「无」的区别一眼可见 —— 否则这两档在画面上没有差别，用户会以为点坏了
    Square,
}

impl EndStyle {
    /// 轮换顺序（点一下走一格）。顺序按"改动幅度从小到大"排：
    /// 箭头 → 无 → 圆头 → 平头，用户最容易先命中"我就是不想要箭头"。
    pub(super) const ALL: [EndStyle; 4] = [
        EndStyle::Arrow,
        EndStyle::None,
        EndStyle::Round,
        EndStyle::Square,
    ];

    /// 下一档（点击循环用）
    pub(super) fn next(self) -> EndStyle {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// 二级条上的短标签（悬停提示 / 无障碍文案；面板里不画字，留给气泡）
    pub(super) fn label(self) -> &'static str {
        match self {
            EndStyle::None => "无",
            EndStyle::Arrow => "箭头",
            EndStyle::Round => "圆头",
            EndStyle::Square => "平头",
        }
    }
}

/// 端点装饰的**几何**（纯函数，好单测）。
///
/// 为什么把几何抽出来：三档装饰 + 两种端点 = 六个分支，画的时候还要乘线宽，
/// 写在 `draw_op` 里就只能靠肉眼比截图。抽成纯算术之后可以直接断言
/// "箭头的尖在终点上""圆头半径随线宽变大""平头的横杠垂直于线身"。
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum EndShape {
    /// 实心三角（三个顶点）
    Triangle([(i32, i32); 3]),
    /// 实心圆：圆心 + 半径
    Disc(i32, i32, i32),
    /// 横杠：两个端点
    Bar((i32, i32), (i32, i32)),
}

/// 三角箭头的长度（**随线宽等比** + 短线保护）。
///
/// `8 + 3×线宽`：头长跟着线宽走（0.6.11 的 `14+2.5×w` 头长偏大且与线宽脱节，
/// owner 2026-12-02「中间线条细，两头粗大的要命」）。短线夹到线长的 60%
/// （下限 6px），长线不受影响。
pub(super) fn arrow_len(w: i32, line_len: f32) -> f32 {
    ((8.0 + w.max(1) as f32 * 3.0).min(line_len * 0.6)).max(6.0)
}

/// 线身在**带装饰的端点**前要退让多少 px（从端点沿线的距离）。
///
/// 为什么必须有这条：装饰是"叠"在线身上的，而 `pline` 的粗线是**每步铺一个
/// w×w 方块**——线身一路画到端点，方头就会：
/// - 三角档：把三角尖**顶平**（owner 的原话"尖头是钝的"，越粗越明显）；
/// - 圆头档：从圆盘背面戳出去一个方角。
/// 退让量的两条硬约束：**小于**装饰长度（线身末端必须藏进装饰里，不许留缝），
/// **大于** w/2（方头自己会往前探出 w/2，不能再探出装饰）。
/// 三角档取 0.7×hl：hl = 14+2.5w > 2w，所以 0.3×hl > 0.6w > w/2 恒成立。
pub(super) fn shaft_backoff(style: EndStyle, w: i32, line_len: f32) -> f32 {
    let wf = w.max(1) as f32;
    match style {
        EndStyle::None => 0.0,
        EndStyle::Arrow => arrow_len(w, line_len) * 0.7,
        /* 圆头 / 平头：退 w/2，方头正好停在端点上，由圆盘 / 横杠封口 */
        EndStyle::Round | EndStyle::Square => wf / 2.0,
    }
}

/// 端点 `tip` 处的装饰；`dir` 是**从线身指向端点**的单位向量（长度为 0 时退化成箭头向右）。
///
/// 返回 `None` = 这一档什么都不画（`EndStyle::None`）。
pub(super) fn end_shape(
    tip: (i32, i32),
    dir: (f32, f32),
    w: i32,
    style: EndStyle,
) -> Option<EndShape> {
    let w = w.max(1);
    /* 方向兜底：两点重合（点一下没拖）时 `dir` 可能是 (0,0)，按"向右"处理 ——
       否则下面除 0 会得到 NaN，`as i32` 变成 0，箭头会缩到看不见。 */
    let (mut ux, mut uy) = dir;
    if ux * ux + uy * uy < 1e-6 {
        ux = 1.0;
        uy = 0.0;
    }
    let len = (ux * ux + uy * uy).sqrt().max(1e-6);
    let (ux, uy) = (ux / len, uy / len);
    /* 垂直向量（左手边） */
    let (px, py) = (-uy, ux);
    let (x1, y1) = (tip.0 as f32, tip.1 as f32);
    match style {
        EndStyle::None => None,
        EndStyle::Arrow => {
            /* 长度公式收进 `arrow_len`（随线宽等比 + 短线保护）。
               半宽取 **0.42×头长**（底宽 ≈ 0.84×头长 ≈ 2.5~3.6×线宽）：
               0.6.11 的 0.55 让三角底比线身宽 4~5 倍，观感就是"中间细两头肥"
               （owner 2026-12-02）。收窄之后头/尾才像"长在线上的箭头"。 */
            let hl = arrow_len(w, len);
            let hw = hl * 0.42;
            let (bx, by) = (x1 - ux * hl, y1 - uy * hl);
            Some(EndShape::Triangle([
                (x1 as i32, y1 as i32),
                ((bx + px * hw) as i32, (by + py * hw) as i32),
                ((bx - px * hw) as i32, (by - py * hw) as i32),
            ]))
        }
        EndStyle::Round => {
            /* 圆头半径**必须明显跟着线宽走**（owner：「箭头的圆头，它还是没有根据
               粗细进行变化」）。老公式 `(w+1)/2 + 1` 只比线身半宽大 1px：w=1 和
               w=24 画出来都只是"线自己的方头被磨了个圆角"，两端观感几乎一样 ——
               这就是 owner 说"没有根据粗细变化"的**代码形态**。

               新公式分三段加：`0.5w` = 盖住线身方头（`shaft_backoff` 把方头退到
               端点内 `w/2`，半径为 w/2 时圆刚好把方头包住，再小就会从圆盘侧面
               戳出一个方角）+ `0.45w` = 让圆盘明显鼓出线身（这才是"圆头"该有的
               样子，而不是"圆角方头"）+ `2px` = 1px 细线也还有 7px 直径。

               复核过的三档（直径 = 2r+1，见 `pdisc`）：
                 w=1 → r=3 → 7px ；w=6 → r=8 → 17px ；w=12 → r=13 → 27px ；
                 w=24 → r=25 → 51px。单调、相邻档差 ≥4px，且 `r > w/2` 恒成立。
               与平头（`2w+6` 的横杠）量级相当但形状完全不同，一眼可分。 */
            /* 0.6.13 v2：owner 看了样本图后选了"圆帽略鼓"（直径约线宽 1.4~1.6 倍），
               所以系数从 0.95 收到 **0.65**。实测直径（`pdisc` 直径 = 2r+1）：
                 w=1 → r=2 → 5px（1px 线只能这样，再小看不见）
                 w=3 → r=3 → 7px   w=6 → r=5 → 11px   w=12 → r=9 → 19px
                 w=18 → r=13 → 27px   w=24 → r=17 → 35px
               与平头（`2w+6` 的 T 形横杠）量级相近但形状完全不同，一眼可分；
               `w ≥ 6` 时直径/线宽 ≤ 2.0（`b8_arrow_round_head_scales_with_width`
               有上界断言，防止以后又被调肥）。 */
            let r = (w as f32 * 0.65 + 1.0).round() as i32;
            /* 兜底：圆盘半径绝不能 ≤ w/2，否则方头会从侧面戳出去（上面的公式
               在 w≥1 时恒不触发，留着是为了把这条不变量写进代码而不是注释里）。 */
            let r = r.max(w / 2 + 1);
            Some(EndShape::Disc(tip.0, tip.1, r))
        }
        EndStyle::Square => {
            /* 横杠长度 = 2×线宽 + 6（下限 8），两端各探出线身一点点才像"平头" */
            let half = ((w * 2 + 6).max(8) / 2) as f32;
            Some(EndShape::Bar(
                (
                    (x1 + px * half) as i32,
                    (y1 + py * half) as i32,
                ),
                (
                    (x1 - px * half) as i32,
                    (y1 - py * half) as i32,
                ),
            ))
        }
    }
}

/* ---------------- 多块拼接方向（owner ⑥） ----------------

   owner：「之前的同事截取多个窗口的时候可以用 tab 来控制是纵向拼一张，
   还是横向拼一张」（现版本连 `Tab` 分支都没有）

   单块时方向**不参与**任何计算（交付路径原样走 `crop_png`），所以这个字段
   在多块出现之前是纯惰性的。间距固定 0（贴边），重叠区**不裁** —— 直接按实际
   矩形横/纵排布，用户框到哪就是哪（这一点写进 `stack_blocks` 的注释）。 */
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum StackDir {
    /// 上 → 下
    Vertical,
    /// 左 → 右
    Horizontal,
}

impl StackDir {
    pub(super) fn toggle(self) -> StackDir {
        match self {
            StackDir::Vertical => StackDir::Horizontal,
            StackDir::Horizontal => StackDir::Vertical,
        }
    }

    /// HUD 次行那句文案（与 0.6.11 的「纵向拼一张」同一个位置）
    pub(super) fn label(self) -> &'static str {
        match self {
            StackDir::Vertical => "纵向拼一张",
            StackDir::Horizontal => "横向拼一张",
        }
    }
}

/* ---------------- 长截图（owner ⑤） ----------------

   owner：「加入一个长截图的按钮在更多里面，点击后可以滚轮进行长截图
   （要提示用户在长截图，并且打开长截图后不可再截取多个不一样的窗口）」

   **本版是最小可用**，边界写在 `Ctx::long_scroll` 的注释里（只纵向、只认滚轮、
   每帧必须有重叠）。缓冲**不碰** `base` / `bits` 的尺寸模型（画布仍是整屏一块），
   拼好的长图单独放一份像素 —— 渲染链一个字没动。 */
#[derive(Clone)]
pub(super) struct LongShot {
    /// RGBA，行优先，长度 = w*h*4（与 `screen::Shot::rgba` 同序，直接喂 `png_of_raw`）
    px: Vec<u8>,
    w: i32,
    h: i32,
}

/// 长截图总高度的上限（像素）。
///
/// 为什么要有：拼接是"滚一次长一屏"，用户一直滚就会一直长。`Vec` 无上限地翻倍，
/// 滚 200 次就是几个 G —— 那不是"功能边界"，是内存泄漏。
///
/// **0.6.18 定为 5000**（owner：「高度最高改为 5000px 就行，不要无限了」）。
/// 中途曾按"无限高度"抬到 200000px，那次是被一句「可以无限高度的长截图」推着走的，
/// 但真用起来 20 万像素的长图**没有读者**：贴图/预览都放不下，导出也只是几万像素里
/// 挑着看。5000px ≈ 一个 1440p 屏的 3.5 倍，够一份长聊天记录 / 一篇文章，
/// 内存也就 700×5000×4 ≈ 14MB —— 到顶就停，并明确告诉用户（别静默丢帧）。
const LONG_MAX_H: i32 = 5_000;

/// 第一帧之前等多久（毫秒）：给目标窗口"收下滚轮 → 重排 → 重绘"的时间。
///
/// 这是**只等的第一次**。老实现把它当"唯一的等待"用（等 80ms 就抓一帧），
/// 于是撞上浏览器/Electron 的平滑滚动动画（通常 200~350ms）时抓到的是动画中间态，
/// 行内容是半滚动/重采样过的，重叠检测必然对不准 —— owner 说的"中间显示有时候
/// 不正确"有一半出在这里。现在它只是轮询的第一拍，见 `LONG_POLL_MS`。
const LONG_SETTLE_MS: u32 = 80;

/// 两次抓帧之间的间隔（毫秒）：**判"停稳了没有"**用的额外快门。
///
/// 为什么 45：平滑滚动一帧 16ms，45ms 里一定跨过 2~3 帧，只要还在动就必然
/// 抓得出差别；同时它足够短，停稳之后不会白等太久。
const LONG_POLL_MS: u32 = 45;

/// 一次抓帧最多抓几张（含第一张）。
///
/// 抓拍时刻 = 80 + n×45。**8 张到 395ms**，覆盖得住 VS Code / Firefox 那种偏长的
/// 平滑滚动动画（QA 算过：6 张只到 305ms，350ms 以上的动画每滚都会被拒）。
/// 再往上加就是"滚一下要等半秒"，手感先垮。抓满还不停就**不用**这一帧并明说 ——
/// 拼进一个半滚动的中间态，比少拼一屏坏得多（错的内容会留在成品里）。
const LONG_POLL_TRIES: u32 = 8;

/// 一滚最多转发几次滚轮。
///
/// 第二次不是"重试抓屏"，而是"这一滚看起来没生效"的补救：换成别的窗口时
/// 第一记滚轮常常只用来抢焦点（消息被吃掉、页面没动），补一记才真滚。
const LONG_ROLL_TRIES: u32 = 2;

/// 手动滚动模式（0.6.17 "B 方案"）的抓帧周期（毫秒）。
///
/// 为什么要有这个模式：真机证明**覆盖层持有焦点时任何注入的滚轮都到不了底下
/// 那个窗口**（前台锁，`SetForegroundWindow` / `AttachThreadInput` / Alt 破解
/// 全部无效，见 `long_scroll_target` 的 ⚠️ 段）。于是改成：覆盖层在长截图期间
/// **挂 `WS_EX_TRANSPARENT`**（鼠标消息整块让给底下窗口），用户自己用滚轮滚，
/// 我们只按这个周期抓帧、拼图 —— 不再有任何注入，也就没有"注入了但没人收"。
///
/// 为什么 **40**（0.6.17 从 110 降下来，owner：「有些明明滚到了但是没有在长截图里面」）：
/// 抓帧周期就是**拼图的最小时间步长**。周期 110ms 时，一次快速滚轮（浏览器平滑
/// 滚动可以跑到 1500px/s 以上）单步就能跨 150~200px；而只要某一帧的位移超过
/// 一屏，重叠就断了 —— 更糟的是**基准不会前进**（`long_shot` 尾部停在原地），
/// 之后每一帧都跟它对不上，整段丢光。周期压到 40ms 后单步只有 60px 量级，
/// 重叠稳定在 700 行以上，才不会漏。
///
/// 能压到 40 的前提是**抓帧改成只抓选区那块矩形**（`long_capture_rect_frame`，
/// 约 2MB / 3~5ms，而不是整屏 16MB / 十几毫秒），并且把"每接一帧就整屏重绘"
/// 降到 250ms 一次（见 `long_accept_frame_ex` 的 `quiet` 分支）——
/// 否则重绘把 UI 线程占满，抓帧反而更慢。
const LONG_LIVE_MS: u32 = 40;

/// 连续多少帧"画面明明动了、却一帧都拼不上"就认输并**跳过这一段**（保住后面的内容）。
///
/// 6 帧 × 40ms ≈ 240ms。为什么不能更小：平滑滚动期间浏览器会在**分数像素**上
/// 重采样画面，那一帧的行签名跟整数位置的对不上，`cands` 直接是 0 —— 这是
/// **正常现象**，滚一下就能自己恢复（真机日志里 3~6 连败的段就是这么来的）。
/// 只有连着 6 帧都接不上，才说明用户一甩真的滚过了一屏多，那一段追不回来了。
///
/// 为什么必须有这一步：基准不前进的话，之后**每一帧**都跟它对不上 —— 真机日志里
/// 出现过 **211 连败**（约 23 秒），也就是用户后面的滚动全丢。宁可留下一处接缝，
/// 也不能让后半场整段消失。
const LONG_MISS_REBASE: u32 = 6;

/// 手动滚动抓帧定时器的 id（`SetTimer` 的第二个参数）。
///
/// 必须与提示条的 `1` 分开：`WM_TIMER` 只靠这个 id 分派，撞在一起会让 20ms 的
/// 提示条计时器被当成抓帧计时器（每秒 50 次整屏抓取，机器直接卡住）。
const LONG_TIMER: usize = 2;

/// **没有历史步进时**的期望位移（像素行）。
///
/// 依据：我们投给目标窗口的是固定一格（`delta = -120`）。Chrome / Electron 在
/// 100% DPI 下一格约 100px（3 行 × 行高 ≈ 3×33），所以"第一次滚、还不知道这个
/// 应用手感"时以 100 行为期望值去挑对齐点。学到真实步进之后就不再用它
/// （见 `Ctx::long_step`）。
///
/// ⚠️ 这是**启发式**：目标应用一格滚 260 行时，首滚仍会挑到步进 100 附近那个
/// 自洽解（差 200 行）。因为缺的那段与已有段像素**逐字节相同**，现象是
/// 「**图比实际短 / 短一个周期**」，内容不乱、也不重复 —— 但确实是少拼。
/// 要彻底消除只能"步进对不上就拒 + 反滚一记补偿"，那是另一套机制，本轮不做。
const LONG_DEFAULT_STEP_ROWS: i32 = 100;

/// 收集重叠候选的**安全上限**（不是"够用就停"）。
///
/// 必须够大：筛选是"先收全、再按步进过滤"，cap 一旦截断，`pool` 里就只剩
/// "从大到小排在最前面"的那几个（它们的步进都很小、离期望值远），空表格那种
/// 页面会因此挑错解。4096 远大于任何真实帧高（≤ 3000），等于不设限，
/// 只防 API 异常时把 Vec 撑爆。
const LONG_OVERLAP_CAP: usize = 4096;


/// 一次"滚一滚 → 抓一帧"的结局。
///
/// 四种必须分开报，因为给用户的话不一样，而且**只有 `Frame` 允许动 `base`**：
/// 其余三种都要把画面原样复原（打洞之后不复原 = 屏幕上留一块透出桌面的洞）。
enum LongGrab {
    /// 拿到了：尺寸对得上、停稳了、而且和屏幕上现在这一帧**不同**
    Frame(Vec<u8>, i32, i32),
    /// 反复抓到的东西和屏幕上那帧逐字节相同 = 这一滚没生效（到底 / 焦点不在可滚动的地方）
    NoScroll,
    /// 抓到了，但页面一直在动（平滑滚动还没停）→ 这一帧不敢用
    ///
    /// 只有真抓帧那一支（`cfg(not(test))`）会产出它；单测注入的假帧走
    /// `long_crop_shot` 直接成功，所以测试构建里这个变体"没人构造"。
    #[cfg_attr(test, allow(dead_code))]
    Unsettled,
    /// 抓到的是一整片**纯色**（见 `frame_is_uniform`）：这块内容读不到。
    ///
    /// 为什么会这样（真机上三种都见过）：
    /// · 被 DWM 保护、不许截屏的窗口（DRM 视频 / 部分 UWP）→ 一块纯黑；
    /// · 洞没真打穿（alpha 归 0 但 RGB 还在）→ 合成出来一块纯白；
    /// · 用户刚好框到一块桌面背景 / 空白页 → 本来就是纯色。
    ///
    /// **绝不能让这种帧进拼接**：纯色帧和长图尾部"到处都能对齐"，
    /// `stack_overlap` 会挑出一个完全自负的解 —— 成品看着像拼上了，内容全是错的。
    /// 所以独立一个结局，明说"读不到"，不硬拼。
    Blank,
    /// 抓屏 / 裁剪本身没成功
    Failed,
}

#[derive(Clone)]
enum Op {
    /// 矩形 / 椭圆最后那个 bool = 形状填充（当前色 20%，不遮底图文字）
    Rect([i32; 4], u32, i32, bool),
    Ellipse([i32; 4], u32, i32, bool),
    /// 直线存**起止两点**，和箭头同一个理由：包围盒装不下方向。
    /// 2026-11-19 owner 报"直线有 bug"，根因就是这里被 `norm4` 归一化成了
    /// "左上 → 右下" —— 从右上往左下拖，画出来的线是反的（对称的，所以看截图
    /// 很难发现，只有带着方向用才露馅）。箭头 0.3.x 踩过同一个坑，这里补上。
    Line((i32, i32), (i32, i32), u32, i32),
    /// 箭头存**起止两点**，不是矩形。
    ///
    /// 为什么单独一种形状：矩形/椭圆/直线只关心包围盒，两点顺序无所谓；
    /// 箭头有方向，一旦被 `norm4` 归一化就只剩"左上 → 右下"。
    /// 2026-11-18 owner 报"箭头没办法指向任意地方"，根因就是这里被当成矩形存。
    ///
    /// **0.6.12（owner ③）起多了两个端点样式 `head` / `tail`**：绿框那两个格子
    /// 现在各自可选「箭头 / 圆头 / 平头 / 无」，`无 + 无` 就是一条直线。
    /// 样式**必须落进 op**（和 `Op::Text` 的 `TextStyle` 同一个理由）：撤销 / 重做
    /// 搬的是 op 本身，只读 `Ctx::arrow_*` 的话，改完头尾样式再撤销，旧箭头会跟着变形。
    Arrow((i32, i32), (i32, i32), u32, i32, EndStyle, EndStyle),
    Pen(Vec<(i32, i32)>, u32, i32),
    Marker(Vec<(i32, i32)>, u32, i32),
    Mosaic([i32; 4]),
    /// 画笔式马赛克：路径点 + 覆盖半径（块大小固定 10）
    MosaicPath(Vec<(i32, i32)>, i32),
    /// 画笔式高斯模糊：路径点 + 覆盖半径。和 `MosaicPath` 同一套交互，
    /// 区别只在于沿路径做的是模糊而不是取块均值。
    BlurPath(Vec<(i32, i32)>, i32),
    Blur([i32; 4]),
    /// 序号：中心点、序号值、颜色
    Number(i32, i32, i32, u32),
    /// 文字：内容 + 基线左上角 + 颜色 + **样式**（粗体 / 斜体 / 字号 / 字体族）。
    ///
    /// 为什么第 5 个参数从 `i32`（纯字号）换成 `TextStyle`：Snipaste 的文字二级条上
    /// 有 B / I / A / 字体族 / 字号五个可调项，只存字号的话"粗体"在落库那一刻就丢了
    /// （画面上是对的、撤销重做之后变回细体，这类 bug 极难发现）。
    Text(String, i32, i32, u32, TextStyle),
    /* ---- 0.4.19：参考稿补齐的工具 ---- */
    /// 色块遮挡：整块实心，彻底盖掉（不透明，和"半透明填充"区分开）
    Block([i32; 4], u32),
    /// 图章：中心点 + 颜色 + 种类（勾 / 叉 / 贴纸笑脸）
    Stamp(i32, i32, u32, Stamp),
    /// 引线气泡：矩形 + 颜色 + 文字（空串 = 只有泡泡）
    Callout([i32; 4], u32, String),
    /// 橡皮擦：笔迹点 + 半径。
    ///
    /// 为什么是"一条笔迹 op"而不是"把碰到的 op 删掉"：Snipaste 的橡皮擦掉的是
    /// **画上去的那一层像素**，擦一半就只掉一半。旧实现（删 op）一擦就是整条标注消失。
    /// 绘制时按半径把 `base`（冻结帧）的像素写回去 —— 块内没被标注覆盖的像素本来就
    /// 等于 base，所以"写回 base"= 这一小块恢复原样；而且它天然可撤销（就是个普通 op）。
    Erase(Vec<(i32, i32)>, i32),
    /// 外部图片（0.6.5「插入图片」）：位置 + 显示尺寸 + 已缩放的 BGRA 像素。
    ///
    /// 为什么像素在**插入时**就缩到显示尺寸：缩放是采样最贵的一步，放进 `draw_op`
    /// 会变成每帧重采样一次（整屏重绘 4~8ms 的预算直接爆）。插入时用 Lanczos3 缩
    /// 一次，渲染只剩一次整数 alpha 混合，移动图片也就只是改 x/y。
    Image(ImgOp),
}

/// 插入图片的载荷。`px` 用 `Arc` 共享：`Op` 是 `Clone` 的，撤销/重做栈来回搬时
/// 不该把几十 MB 的像素缓冲复制一遍。
#[derive(Clone)]
struct ImgOp {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    /// BGRA，长度 = `w * h * 4`，与冻结帧 `Ctx::base` 同字节序。
    px: std::sync::Arc<Vec<u8>>,
}

impl ImgOp {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// 图章的种类
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stamp {
    Check,
    Cross,
    Smiley,
}

/* ---------------- 图章的圆底色（owner 2026-11-2x：「更多里面打钩图章应该是绿色」）

   勾/叉是**语义色**，不跟当前标注色走：红色对勾在任何语言里都不是"通过"。
   两个常量都按"白勾/白叉压在上面要够清楚"选的（对白字对比度 4.4 / 5.0），
   而且深浅主题都是同一块实心圆，不依赖主题底。

   **颜色必须写进 `Op`**（`Op::Stamp(x, y, c, k)` 的 `c`），不能只在这里画的时候
   按种类临时上色：撤销 / 重做搬的是 op 本身，绘制期再算一遍的话，
   改完调色板再重做，旧图章的颜色会跟着变。

   贴纸（`Smiley`）保持跟随标注色 —— 它是装饰，不是语义。 */
const STAMP_CHECK_COLOR: u32 = 0x1F8A4C;
const STAMP_CROSS_COLOR: u32 = 0xD32F2F;

/// 一枚图章落库时该带的颜色：`ink` 只对"跟随标注色"的那几种生效。
fn stamp_color(kind: Stamp, ink: u32) -> u32 {
    match kind {
        Stamp::Check => STAMP_CHECK_COLOR,
        Stamp::Cross => STAMP_CROSS_COLOR,
        Stamp::Smiley => ink,
    }
}

/// 文字标注的样式（`Op::Text` 的第 5 个字段）
///
/// `family` 存的是 `FONTS` 里的**字体名**而不是下标：撤销/重做栈里的 op 会跟着
/// `Ops` 一起搬来搬去，存下标的话以后往 `FONTS` 里插一个字体，旧 op 的字体会整体错位。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct TextStyle {
    /// 实际像素高（由二级条的档位经 `text_px()` 换算而来）
    size: i32,
    bold: bool,
    italic: bool,
    family: &'static str,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            size: text_px(TEXT_SEL_DEF),
            bold: false,
            italic: false,
            family: FONTS[0],
        }
    }
}

impl Op {
    /// 脏矩形（擦橡皮与重绘判据用）。箭头这里必须**归一化**：
    /// 端点可以是任意方向，但包围盒只能是正矩形。
    fn bbox(&self) -> [i32; 4] {
        match self {
            Op::Rect(a, _, _, _) | Op::Ellipse(a, _, _, _) | Op::Mosaic(a) => *a,
            Op::Blur(a) => *a,
            /* 直线 / 箭头：端点方向任意，包围盒只能先归一化 */
            Op::Line(p0, p1, _, w) => {
                let r = norm4(*p0, *p1);
                let pad = w + 2;
                [r[0] - pad, r[1] - pad, r[2] + pad * 2, r[3] + pad * 2]
            }
            Op::Arrow(p0, p1, _, w, _, _) => {
                let r = norm4(*p0, *p1);
                let pad = w + 2;
                [r[0] - pad, r[1] - pad, r[2] + pad * 2, r[3] + pad * 2]
            }
            Op::Number(x, y, _, _) => [*x - 14, *y - 14, 28, 28],
            Op::Block(a, _) => *a,
            Op::Stamp(x, y, _, _) => [*x - 18, *y - 18, 36, 36],
            Op::Callout(a, _, _) => *a,
            Op::MosaicPath(p, r) | Op::BlurPath(p, r) => {
                let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
                for (x, y) in p {
                    x0 = x0.min(*x - r);
                    y0 = y0.min(*y - r);
                    x1 = x1.max(*x + r);
                    y1 = y1.max(*y + r);
                }
                [x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)]
            }
            Op::Pen(p, _, w) | Op::Marker(p, _, w) => {
                let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
                for (x, y) in p {
                    x0 = x0.min(*x);
                    y0 = y0.min(*y);
                    x1 = x1.max(*x);
                    y1 = y1.max(*y);
                }
                [x0 - w, y0 - w, (x1 - x0) + w * 2, (y1 - y0) + w * 2]
            }
            Op::Text(_, x, y, _, st) => [*x, *y - st.size, st.size * 40, st.size + st.size / 2],
            Op::Erase(p, r) => {
                let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
                for (x, y) in p {
                    x0 = x0.min(*x - r);
                    y0 = y0.min(*y - r);
                    x1 = x1.max(*x + r);
                    y1 = y1.max(*y + r);
                }
                if p.is_empty() {
                    [0, 0, 0, 0]
                } else {
                    [x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)]
                }
            }
            Op::Image(im) => [im.x, im.y, im.w, im.h],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drag {
    None,
    NewSel,
    MoveSel,
    Resize(usize), // 0..7 左上/右上/左下/右下/上中/下中/左中/右中（见 `handle_hit`）
    Draw,
    /// 拖动已插入的图片（Select 点中图片本体时）；下标指向 `ops`。
    MoveImg(usize),
}

/// 一次交付的结果：覆盖层 → 会话线程 → `am_snip_finish`。
///
/// 为什么从三元组改成具名结构：`board` 这条新去向要额外带"目标板 key"，
/// 而三元组里塞第四个 `Option<String>` 只会让每个构造点都变成一串 `, None`。
/// 具名字段还能让"取消"（`action = "cancel"`）这件事在阅读时一眼看出来。
pub struct Done {
    pub action: String,
    pub png: Vec<u8>,
    pub place: [f64; 4],
    /// 目标板 key（`tag:x` / `coll:N` / `snap:N`）；只有 `board` 有
    pub target: Option<String>,
    /// 交付入口（`btn` / `ctrl+b` / …），**只进日志**：出问题时要能一眼看出是谁触发的
    pub from: Option<String>,
}

impl Done {
    /// 「取消」：不产生任何交付（`run` 会把 `action == "cancel"` 折成 None）
    fn cancel() -> Done {
        Done {
            action: "cancel".to_string(),
            png: Vec::new(),
            place: [0.0; 4],
            target: None,
            from: None,
        }
    }
}

struct Ctx {
    w: i32,
    h: i32,
    /// 虚拟桌面左上角在屏幕坐标系里的位置（HUD 显示绝对坐标用）
    ox: i32,
    oy: i32,
    /// 主窗当前主题对应的那一套色（`run` 时定下来，整场截图不变）
    pal: Palette,
    mem: Hdc,
    bits: *mut u8,
    base: Vec<u8>,
    dim: Vec<u8>,
    /// **不许压暗的矩形**（物理像素，相对虚拟桌面左上角）—— 0.6.12 起**不再使用**。
    ///
    /// 历史：0.6.x 用它把屏幕上的贴图窗在压暗之后再盖成 100% 亮度
    /// （owner 2026-11-19「截图时原本贴在图上的不许消失」）。
    /// 0.6.12 owner ① 的口径反过来了（「截图时贴图窗没有像周围一样变灰」），
    /// 于是 `fill_base` 里那段提亮被删掉；字段留着是为了**不改 `run` 的签名**
    /// （`main.rs` 还在传，删参数要动两个文件），且下一轮想恢复"某些矩形提亮"
    /// 时不用再想一遍坐标系换算。**当前没有任何代码读它**，故意加 `allow`。
    #[allow(dead_code)]
    keep: Vec<[i32; 4]>,
    sel: Option<[i32; 4]>,
    sel0: [i32; 4],
    /// 多框选（0.4.24）：已确认的选区块集合。在已有块**外面**再拖 = 追加一块，
    /// 右键 = 移除当前块；交付取所有块的**并集**（块内不透明、块间透明）。
    /// 单块时行为与老版本完全一致。
    areas: Vec<[i32; 4]>,
    ops: Vec<Op>,
    redo: Vec<Op>,
    tool: Tool,
    color: u32,
    width: i32,
    drag: Drag,
    anchor: (i32, i32),
    cur: (i32, i32),
    pts: Vec<(i32, i32)>,
    bar: [i32; 4],
    /// 正在拖的那一笔（实时预览，不进 ops）
    preview: Option<Op>,
    /// 遮罩类工具（马赛克 / 高斯模糊）的形态：false = 拖矩形，true = 当画笔随手涂。
    /// 这一版二级条上**没有**形态开关（Snipaste 也没有），默认走拖矩形；
    /// 字段本身保留 —— `make_op` / `draw_op` / 单测都在用它，删了是纯破坏。
    brush: bool,
    /// 下一个序号（放下一个数字标记时 +1）
    number_next: i32,
    /// 主条上悬停的按钮下标（分隔条不算）
    hover: Option<usize>,
    /// **按下中的主条格子下标**：`on_mouse` 的 down 里置位、up 里清掉。
    /// 只影响"画成什么"，不参与任何命中/分派 —— 所以它不会改行为。
    press: Option<usize>,
    /// 当前形状（矩形 / 椭圆）：主条第一格画的就是它。Snipaste 的"形状工具"是
    /// 一个带二级条的工具，具体画什么由二级条决定，所以它必须和 `tool` 分开存。
    shape: Tool,
    /// 马赛克格的形态：false = 马赛克，true = 高斯模糊（二级条的"马赛克格"按钮切）
    mosaic_blur: bool,
    /// 马赛克 / 模糊强度 1..=10（默认 6，照实拍二级条里的数值）
    strength: i32,
    /// 箭头的**头（起点）/ 尾（终点）**样式（owner ③）。
    ///
    /// 0.6.11 这里是 `arrow_style: u8`（0/1 两种"样式"，其实画出来一模一样），
    /// 现在换成两端各自可选的 `EndStyle`；二级条那两格点的就是它俩。
    /// 默认 `头 = 无 / 尾 = 箭头`，落库出来的 op 与 0.6.11 的像素一致。
    arrow_head: EndStyle,
    arrow_tail: EndStyle,
    /// 文字：粗体 / 斜体 / 字体族下标 / 字号档位下标
    bold: bool,
    italic: bool,
    font: usize,
    text_sel: usize,
    /// 打开中的下拉（字体 / 字号）与它的几何、悬停项。
    /// **同一时刻只允许一个**，且几何由 `drop_layout` 算一次、绘制与命中共用。
    drop: Option<DropKind>,
    drop_hover: Option<usize>,
    drop_rect: [i32; 4],
    /// 橡皮擦半径（二级条"大小"格在 4 档里轮换；默认 17，与实拍悬停提示一致）
    eraser_r: i32,
    /* ---------- 荧光笔「本笔内每像素只混一次」的遮罩（AM-0008） ----------

       为什么需要它：粗线是"沿 Bresenham 每步盖一个 lw×lw 的方章"画的，相邻两步
       重叠 lw-1 列 —— 直接按 alpha 混就会把同一像素混 lw 次（0.40 的薄色当场堆成
       实心，折返/慢拖处还出现深浅斑块）。见 `Ctx::marker_stroke`。

       两张表都**常驻**，只是每笔开头清空被涂过的那几个格子（`marker_touched`）——
       整屏 memset 在 4K 下是 8MB/帧，拖一笔就掉帧。 */
    /// 本笔已混过的像素标记（1 字节/像素，0 = 没混过）
    marker_mask: Vec<u8>,
    /// 本笔真正混过的像素下标（事后按它精确清 `marker_mask`，不清整屏）
    marker_touched: Vec<u32>,
    /* ---------- 内嵌色板 + 取色器（AM-C1） ----------
       以前这里只有一个 `color_req: bool`（待弹系统取色器）。现在整块面板都在
       `Ctx` 里跑，四个字段各管一件事，**没有**任何"待处理请求"：它不阻塞，
       点开就在这一帧画出来。 */
    /// 面板开着没有（点二级条的当前色色块切换；点面板外 / Esc / 点预设格收起）
    color_open: bool,
    /// 面板矩形（`color_panel_layout` 算一次，绘制与命中共用）
    color_panel: [i32; 4],
    /// 正在拖的那一维（按下定死，抬起清空）
    color_drag: Option<ColorPart>,
    /// 拖拽中的**精确 HSV**。
    ///
    /// 为什么不能每帧从 `self.color` 反算：`rgb_to_hsv` 在 s=0（灰）或 v=0（黑）时
    /// 给不出色相（只能回 0 = 红）。用户把明度拖到底、再拖回中间，色相就自己跳成红色
    /// —— 这就是"回弹"。面板开着时以这里为真源，收起时置 `None` 交还给 `self.color`。
    color_hsv: Option<(f32, f32, f32)>,
    /// 分裂按钮右段（复制格右侧 14px）是否悬停 —— 只在悬停时画 ▾
    more_hover: bool,
    /// `[复制|▾]` 的下拉是否展开
    menu_open: bool,
    /// 下拉矩形（绘制与命中共用）
    menu: [i32; 4],
    /// 下拉里悬停的条目（0..MENU_ITEMS）。**没有它，菜单里鼠标移过去毫无反馈** ——
    /// owner 2026-11-21 的截图报的就是这个：三行长得一模一样，看不出要交付哪一条。
    /// AM-0003 起取值是 `menu_row_at` 的**位置下标**（3 = 分隔线不参与悬停，4 = 二级入口）。
    menu_hover: Option<usize>,
    /* ---- 「加到灵感板」（AM-0003） ---- */
    /// 二级面板开着没有：`Some(触发它的那行下标)`。同屏只允许一个（和托盘一个规矩）。
    sub_open: Option<usize>,
    /// 二级面板里悬停的那一行
    sub_hover: Option<usize>,
    /// 二级面板矩形（`sub_layout` 算一次存下来，绘制与命中共用）
    sub: [i32; 4],
    /* ---- Snipaste 的二级选项条（这一版新增） ---- */
    /// 二级条的矩形（0 宽 = 不画）。`subbar_layout` 算一次，绘制与命中共用。
    /// 位置：主条左对齐正下方 4px；主条上方放得下时也可以翻上去（见 `subbar_layout`）。
    subbar: [i32; 4],
    /// 二级条里悬停的那一格下标（`subbar_items()` 的下标，-1 用 Option 表达）
    subbar_hover: Option<usize>,
    /// 正在拖强度滑块（按下到抬起之间，鼠标移动都改强度）
    slider_drag: bool,
    /// 「加到灵感板」的候选（**开窗时采集一次**：覆盖层是消息循环，中途没法再问后端）
    targets: SnipTargets,
    /// **未选区态提示**的矩形（AM-0004 新增）。0 宽 = 不画 ——
    /// 与 `menu` / `sub` / `subbar` 同一套判据惯例。
    /// 它是**纯提示不可点**：不进任何命中，`on_mouse` 一个字不改。
    hint: [i32; 4],
    /// 形状填充（当前色 20%）
    fill: bool,
    hwnd: Hwnd,
    /// 右下角提示面板的矩形（`draw_keys` 算出来记下，测试要断言这块的 alpha）
    keys: [i32; 4],
    editor: Hwnd,
    editing: Option<(i32, i32)>,
    /// "待收尾"的输入框：`Some(t)` = 用户已经要求收掉它（Esc），但那一刻键还按着，
    /// 所以**只登记、不动窗口与焦点**（`t` = 登记时刻，兜底超时用）。
    ///
    /// 为什么必须有这个中间态：见 `Ctx::esc_closes_editor` 的 ⚠ 段 ——
    /// 在键还按着的时候销毁焦点窗口并搬焦点，系统会把这一记键补投给新焦点窗口，
    /// Esc 于是变成"取消整个截图"（E2E 用例 16 二轮的真机 bug）。
    close_pending: Option<std::time::Instant>,
    /// **吞键闩**：这记物理 Esc 已经被输入框消费过了，抬起之前再来 0x1B 一律不算
    /// （P0：一记按键只许消费一次）。
    ///
    /// 置位点：`esc_closes_editor_with` —— **正常路径（等抬键再收）和兜底路径共用同一处**，
    /// 不留两条不一致的路径；`finish_pending_editor_close` 在"键还按着就强行收尾"
    /// 那一刻**幂等重申一次**（那正是"违禁操作"发生的现场，把闩钉死在那里最好读）。
    /// 清除点**只有一个**：消息循环观察到 Esc **物理抬起**（`clear_esc_swallow_if_released`）。
    ///
    /// 闩命中时 `WM_KEYDOWN 0x1B` 的"退出会话"那一档整记丢弃 ——
    /// 不管多出来的 0x1B 是系统补投、键盘自动重复，还是队列里本来就有两条，
    /// **一记物理按键的效果都只剩一次**。它兜的正是最危险的那一刻：
    /// ① 兜底超时（按住 Esc 超过 `EDIT_CLOSE_PENDING_MAX_MS`）强行收尾 ——
    ///    那一刻键还按着、焦点却搬了，补投的前提重新成立；
    /// ② 以后任何人再把"销毁焦点窗口"提前，闩仍然按着。
    ///
    /// 为什么必须按"物理抬起"清而不是按时间清：按时间清要么短了漏掉自动重复，
    /// 要么长了把用户"再按一次退出会话"吞掉。抬起是这件事唯一准确的边界。
    esc_swallow: bool,
    /* ---- 取色器 / 窗口识别（0.5.x） ---- */
    /// 光标在客户区里的位置（物理像素）。放大镜和窗口识别都读它。
    mouse: Option<(i32, i32)>,
    /// 色值格式：false = `R, G, B`，true = `#RRGGBB`（Shift 切换）
    hex: bool,
    /// 光标下待识别的顶层窗口矩形（虚拟桌面坐标，已 clamp）
    win_hit: Option<[i32; 4]>,
    /// 按下瞬间抓到的窗口矩形 —— 抬起时位移小于 `CLICK_SLOP` 就用它当选区
    press_win: Option<[i32; 4]>,
    /// 本次按下后是否真的拖动过（区分「单击截窗」与「自由框选」）
    moved: bool,
    /* ---- 插入图片（0.6.5） ---- */
    /// 待处理的插入请求（画面坐标）。`:Image` 工具单击画布时只登记落点，
    /// 真正的选图对话框在 `wnd_proc` 里、**锁释放之后**才弹 —— 它是阻塞的，
    /// 攥着 `CTX` 锁去等用户挑文件会把整个覆盖层卡死。
    img_req: Option<(i32, i32)>,
    /// 当前用 Select 点中的图片 op 下标（拖拽 / Delete 都靠它）。
    /// 只认 `Op::Image`，撤销后下标可能失效，用之前一律重新核对。
    sel_op: Option<usize>,
    /// 拖图片时，按下那一刻的原矩形；移动量 = 当前点 - `anchor`。
    img0: [i32; 4],
    /// 一次性提示（插入失败等）：文案 + 出现时刻。到点自动消失。
    notice: Option<(String, std::time::Instant)>,
    /// 提示条的**落点**（AM-0006）。`Some(p)` = 浮在光标 `p` 旁边的小胶囊
    /// （滚轮调线宽的反馈）；`None` = 顶部居中的横幅（插入失败那类）。
    /// 同一个 `notice` 走两种摆法，没有再养第二套提示状态。
    notice_at: Option<(i32, i32)>,
    /// 提示的存活毫秒数。不同用法差一个数量级（2600 vs 900），所以按次给。
    notice_ttl: u64,
    /// 当前**已经设下去**的指针（AM-0006）。`WM_MOUSEMOVE` 靠它判"要不要补一次
    /// `SetCursor`" —— 不比就每帧都设，光标会闪；比了就只在真变了时设。
    cur_kind: CursorKind,
    /// 滚轮 delta 的**余量**（AM-0006）。
    ///
    /// 传统滚轮一格是 120，但高分辨率滚轮 / 精密触控板一次只报 15~60。
    /// 上一版拿"是否 > 0"直接当一步：细粒度设备要么一滚就飞（按每条消息算一步），
    /// 要么凑不满 120 就永远不动 —— 两种表现都是"滚轮没法用"。
    /// 这里按 120 累加取整，余量留下次，粗细和手感才对得上。
    wheel_acc: i32,
    /* ---------- 「更多」格的扩展工具面板 ---------- */
    /// 面板开没开（点主条「更多」格切换；点别处 / ESC / 选中一项都关）。
    /// 注意与 `more_hover: bool`（复制格右段 ▾ 的悬停，AM-0004）是**两回事**。
    more_open: bool,
    /// 面板里悬停的是第几行（画悬停底用）。
    more_row: Option<usize>,
    /// 面板矩形（`more_layout` 算一次，绘制 `draw_more` 与命中 `more_hit` 读同一份）。
    more: [i32; 4],
    /* ---------- 多块拼接方向（owner ⑥） ---------- */
    /// 多块交付时怎么排（`Tab` 切）。单块时**完全不参与**计算。
    stack_dir: StackDir,
    /* ---------- 长截图（owner ⑤） ---------- */
    /// 拼好的长图。`Some` + `long_on = false` = "已经滚完了，等用户交付"。
    long_shot: Option<LongShot>,
    /// 是否**正在**长截图模式（提示条常驻、滚轮改成抓帧、禁止新框选）。
    /// 与 `long_shot` 分开存：Esc 只关模式、不丢结果 —— 否则用户滚了 30 屏，
    /// 一按 Esc 就全没了（那是"丢数据"，不是"结束"）。
    long_on: bool,
    /// 长截图的取样矩形（进入模式那一刻的选区，**之后不再变**）：
    /// 每帧都按它去裁新画面，宽度/高度固定，拼接才可能像素级对齐。
    long_rect: [i32; 4],
    /// **上一滚实际走了多少行**（`None` = 本场还没成功接过帧）。
    ///
    /// 为什么必须记：一格滚轮在各应用里走的距离不一样（Chrome ~100px、
    /// 终端是 3 行、某些阅读器更远），而**像素完全周期**的内容（等高表格行、
    /// 横格纸、空网格）里"重叠多少"天然多解 —— 只靠内容比对分不出哪个解是真的。
    /// 记住上一滚的位移之后，下一个解就能按"与它同量级"来挑（见 `stack_overlap`
    /// 的 ④⑤ 两条），这是把"中间少一段"从**随机发生**压到**只在首滚可能发生**的关键。
    long_step: Option<i32>,
    /// 长截图提示条的矩形（0 宽 = 不画）。与 `hint` 同一套"布局算一次"的纪律。
    long_hint: [i32; 4],
    /// **当前这个洞的矩形**（窗口内 0 基坐标，`None` = 没打洞）。0.6.15 新增。
    ///
    /// 为什么必须记下来：`long_hole_open` 是"把 `bits` 上这块清零"，而 `render()`
    /// 每次都从 `base` / `dim` **整块重画** `bits` —— 只要中间发生任何一次重绘
    /// （鼠标动一下 → `on_move` → `render()`；`long_accept_frame` 成功那条也要
    /// `render()` 刷新提示条），洞就被填回去，抓帧抓到的是**我们自己的冻结帧**，
    /// 「这一滚有没有生效」永远判不出来（真机症状：页面一格都没滚，长图也从没变长）。
    /// 记下矩形之后 `render()` 末尾会把洞**重新打一遍**（见 `Ctx::punch_hole`），
    /// 于是"洞"从"一次性的清零动作"变成"一个会自己维持的状态"。
    long_hole: Option<[i32; 4]>,
    /// **正在注入滚轮**的闩（默认 false）。
    ///
    /// 为什么必须有：`long_scroll_target` 注入的那一记滚轮，正常情况下会穿透到
    /// 底下那个窗口（洞已经把命中测试让出去了，见 `long_hole`）；但"悬停滚动"被
    /// 系统设置关掉、或某些键鼠驱动 / 远程桌面把滚轮消息改投焦点窗时，它仍可能被
    /// 我们收下 —— 而那一刻 `CTX` 锁正被 `long_scroll` 握着。`WM_MOUSEWHEEL`
    /// → `wheel_at` → `long_scroll` 会再锁一次 `CTX`，std 的 Mutex 不可重入 →
    /// **整条 UI 线程自死锁**（症状是截图界面永久冻住，只能杀进程）。
    /// 所以 `WM_MOUSEWHEEL` 分支最前面一看到它就立刻返回（见 `wnd_proc`）。
    long_injecting: bool,
    /// 被当成"注入回声"吃掉的滚轮条数（纯诊断，进 `[long]` 那行埋点）。
    ///
    /// 判据见 `INJECT_TAG`：`dwExtraInfo` 精确等于我们的标记才算回声。
    /// 0.6.15 之后它回答的问题变了：不再问"临时挂的穿透样式有没有起作用"
    /// （那个样式已经删掉，见 `long_scroll_target` 的 ⚠️ 段），而是问
    /// **"有没有哪个驱动 / 远程桌面把注入的滚轮同步回投给我们"** ——
    /// 洞穿透时正常路径下它不该回到我们这里，所以这个数只要持续变大就说明
    /// 环境里有东西在改投滚轮，那时只能靠下面这道 `INJECT_TAG` 兜住不自滚。
    ///
    /// ⚠️ **一场累计，不按滚归零**（QA 复判订正）。原实现想在 `long_log_roll`
    /// 末尾清零，做到"这一行里的 echo 就是这一滚的" —— 做不到，原因是
    /// **`long_scroll` 全程不泵消息**（`long_grab_stable` 只有 `Sleep`，
    /// 全仓 `DispatchMessageW` 只在主循环那一处）：回声只可能在 `long_scroll`
    /// **返回之后**才被处理，所以任何一行的 `echo` 记的都是**上一滚**的数。
    /// 按滚清零只会让字段恒为 0（更糟）；而"上一滚的数"摆在"这一滚"的同一行里，
    /// owner 必然误读成"这一滚穿透失效了"。
    /// 所以改成**单调累计**：`echo` 只增不减，>0 且持续变大 = 有东西在改投滚轮，
    /// 一直是 0 = 主路径干净。没有"这一行属于哪一滚"的歧义，也就没有误读。
    long_echo_n: u32,
    /// 待落盘的 `[long]` 埋点（**攒着，出锁才写**）。
    ///
    /// 为什么不能就地写：`long_log_roll` 是在 `CTX` 锁内被调到的
    /// （`wnd_proc` 的 `WM_MOUSEWHEEL` 持锁直到 `wheel_at` 返回），
    /// 而 `log_runtime` 每次都 create_dir_all + append + writeln —— 持锁做磁盘 I/O
    /// 是本文件自己立的规矩（见 `run` 里"锁已放开：这时候才打日志"那一句）。
    /// 每滚还要写两次（主路径 + 兜底各一行），将来查"滚动卡顿"一定会先怀疑它。
    /// 收口在 `wnd_proc`：锁放开后 `std::mem::take` 出去批量写。
    long_log_pending: Vec<String>,
    /// 进入长截图那一刻的**真实光标位置**（屏幕坐标）；`exit_long` / `drop_long` 还原。
    ///
    /// 为什么必须存：注入滚轮要把光标搬到选区中心（Chromium 只认 `GetCursorPos`），
    /// 不还回去的话用户退出截图后发现鼠标跑到屏幕中间了。存成 `Option` 是为了
    /// "记了就一定还、还过就不许再还"（还两次会把光标带到一个过期的位置）。
    long_cursor_prev: Option<[i32; 2]>,
    /* ---------- 长截图 · 手动滚动（0.6.17 "B 方案"） ---------- */
    /// 手动滚动模式是否激活：覆盖层已挂 `WS_EX_TRANSPARENT`、抓帧定时器已起。
    ///
    /// 与 `long_on` 分开：`long_on` 是"用户点了长截图"这件事（提示条、禁新框选），
    /// 这个只是"输入已经让给底下窗口"这一层。两者成对进出，但收尾动作不同 ——
    /// `long_on` 关掉之后长图还在（要留给用户交付），而这层必须收干净，
    /// 否则**整块截图界面从此点不动**（穿透样式没摘）。
    long_live: bool,
    /// 上一拍抓到的帧（`long_capture_frame` 的 RGBA）。
    ///
    /// 只用来回答一个问题：**这一拍和上一拍有没有真的变**（`long_row_diffs`）。
    /// 没变就不必去跑重叠检测（那是 O(h·w) 的活），插入符闪一下也不该触发拼接。
    /// 用 `replace` 移动而不是 clone：一帧 670×810×4 ≈ 2.1MB，110ms 一次 clone
    /// 就是 20MB/s 的白拷。
    long_live_prev: Option<Vec<u8>>,
    /// **连续多少帧"画面动了但拼不上"**（`LONG_MISS_REBASE` 到了就重定基）。
    ///
    /// 为什么需要：手滚一旦快过"一屏 / 一个抓帧周期"，重叠就断，而基准
    /// （`long_shot` 尾部）**不会自己前进** —— 之后每一帧都跟它对不上，整段丢光。
    /// 这个计数器是"认输并保住后面"的开关：与其一直失败，不如承认这一段没了、
    /// 把基准推到当前画面继续拼（并明确告诉用户跳过了多少）。
    long_miss: u32,
    /// 撞到 `LONG_MAX_H` 之后**只提示一次**。
    ///
    /// 手动滚动是 40ms 一帧：不节流的话，用户滚到 5000px 之后每一帧都会撞上限，
    /// 提示条就被同一句话刷满（看着像卡住了）。一场只提一次，`long_live_start`
    /// 与 `long_live_stop` 各复位一次。
    long_maxh_told: bool,
    /// **这一场已经撞到 `LONG_MAX_H` 上限并收工**。
    ///
    /// 为什么要单独一个字段：`show_notice` 的横幅在这里**画了却上不了屏**
    /// （`draw_notice CAP` 有日志、截图里没有横幅，见 pitfalls 136）。
    /// 所以提示改成三条腿一起走：① 横幅（可能看不见，但不花钱）② 顶部常驻条
    /// `long_hint`（长截图期间一直显示的同一个胶囊，退出后靠这个字段继续显示）
    /// ③ 选区左上角 HUD 的次行追加「已到上限」—— HUD 是**一定会重绘**的那一处，
    /// 真机上撞上限后它就是 900 × 4991，用户抬眼就能看到为什么滚不动了。
    long_capped: bool,
    /// 上一次**整屏重绘**的时刻（手动滚动时用来限流，见 `long_accept_frame_ex`）。
    ///
    /// 40ms 抓一帧、每帧都 `render()` 的话，UI 线程会被 8~10ms 的重绘占满，
    /// 抓帧本身被挤到 80ms 以上 —— 越拼越慢、越慢越漏，正是本轮要修的病。
    /// 洞里显示的是**实时页面**（不是我们画的），所以除了提示条上那个「已拼 Npx」
    /// 之外没有任何东西需要跟着每帧更新。
    long_render_at: Option<std::time::Instant>,
    // 交付结果
    done: Option<Done>,
}

unsafe impl Send for Ctx {}

static CTX: Mutex<Option<Box<Ctx>>> = Mutex::new(None);
static CUR: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/* ---------- 文字输入框的配色（AM-0007 修 2 ①） ----------

   **为什么是三个静态量，而不是从 `Ctx` 现取**：`WM_CTLCOLOREDIT` 是 EDIT
   在绘制前发给父窗口的，而这条消息**极可能就在 `WM_SETFONT` 的同步重绘里回来** ——
   那一刻 `CTX` 的锁还在 `on_mouse` 手上（`start_text` 是从那儿调的）。
   在消息处理里再 `CTX.lock()` 会当场自锁死（std 的 Mutex 不可重入）。
   所以配色由 `start_text` 写进静态量，`wnd_proc` 只读不锁。

   底刷同理：**只留一把**，换色时先删旧的。每个 `WM_CTLCOLOREDIT` 建一把新的
   是教科书式的 GDI 句柄泄漏（一次输入能刷几十次）。

   **`EDIT_KEY` 不是"底色"**（owner 2026-11-2x：「文本输入不需要背景色块」）：
   它是**色键**，框内刷满它再由 `LWA_COLORKEY` 整片抠成透明，所以能看到底图原像素。
   `edit_fill()` 只在**色键挂不上**的兜底路径里才有意义（那时必须回到不透明底，
   否则整块键色会上屏 —— 比"有块底色"更难看）。 */
static EDIT_INK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x1A1A18);
static EDIT_KEY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0xF2F2F2);
static EDIT_BRUSH: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/* ---------- 插入符（owner ②） ----------

   owner：「输入文字的光标也没有变成和软件主界面中搜索框中的光标一样」。
   上一轮改的是**鼠标指针**（`IDC_IBEAM`，见 `CursorKind::IBeam`），
   这一条说的是**插入符（caret）** —— 两个完全不同的东西：
   · 指针是"鼠标长什么样"，由 `SetCursor` 管；
   · 插入符是"打字位置那条闪的竖线"，由 `CreateCaret` / `ShowCaret` 管。

   EDIT 自己建的插入符宽度跟系统设置走（高 DPI 下 1 逻辑像素 = 2~3 物理像素），
   而且它建在**色键透明的分层窗**上，观感就是"一块发虚的方块"。
   这里用一张 **1px 宽的 32bpp 位图**做彩色插入符：
   宽度锁死 1px、高度 = 字号、颜色 = 当前标注色 —— 与 WebView 的 `caret-color`
   同一个观感。

   `EDIT_CARET_BMP` 存那张位图的句柄：`CreateCaret` 不接管所有权，位图必须由我们
   在**输入框销毁之后**（caret 随窗口一起没了）删除，否则每次打字漏一个 DIB。 */
static EDIT_CARET_BMP: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 插入符的像素：**1px 宽 × h 高**，颜色 = `ink`（BGRA，与 `Ctx::base` 同序）。
///
/// 纯函数 —— 单测直接验"宽度是 1px、高度是字号、颜色就是标注色"这三件事。
pub(super) fn caret_pixels(ink: u32, h: i32) -> Vec<u8> {
    let h = h.clamp(6, 400);
    let mut v = vec![0u8; (h as usize) * 4];
    for i in 0..h as usize {
        v[i * 4] = (ink & 0xFF) as u8;
        v[i * 4 + 1] = ((ink >> 8) & 0xFF) as u8;
        v[i * 4 + 2] = ((ink >> 16) & 0xFF) as u8;
        v[i * 4 + 3] = 255;
    }
    v
}

/// 把 `ed` 的插入符换成 1px 彩色细线；建不出来就退回"系统实心 + 宽度 1"。
///
/// 调用时机：`start_text` 里 `SetFocus(ed)` 之后。EDIT 拿到焦点时会先建自己的
/// 插入符，我们**再建一次**把它顶掉（同一个窗口同一时刻只有一个 caret）。
unsafe fn set_edit_caret(ed: Hwnd, ink: u32, h: i32) {
    use std::sync::atomic::Ordering;
    if ed == 0 {
        return;
    }
    let h = h.clamp(6, 400);
    let mut bi = BitmapInfo::default();
    bi.header.bi_size = std::mem::size_of::<BitmapInfoHeader>() as u32;
    bi.header.bi_width = 1;
    bi.header.bi_height = -h;
    bi.header.bi_planes = 1;
    bi.header.bi_bit_count = 32;
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(0, &bi, 0, &mut bits, 0, 0);
    if bmp != 0 && !bits.is_null() {
        let px = caret_pixels(ink, h);
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u8, px.len());
        /* 传彩色位图时 `w/h` 必须给 0（尺寸由位图决定），否则系统按 w/h 重画 */
        if CreateCaret(ed, bmp, 0, 0) != 0 {
            /* **不删旧位图**：它可能正是当前 caret 用的那张，删了就是野指针。
               旧句柄留在 `EDIT_CARET_BMP` 里，等输入框销毁时统一回收（见 `commit_text`）。 */
            EDIT_CARET_BMP.store(bmp, Ordering::SeqCst);
            ShowCaret(ed);
            return;
        }
        DeleteObject(bmp);
    }
    /* 兜底：系统插入符，但宽度锁 1px、高度锁字号 —— 至少不是一块方块 */
    CreateCaret(ed, 0, 1, h);
    ShowCaret(ed);
}

/// 输入框销毁之后回收插入符位图（**必须在 `DestroyWindow(ed)` 之后调**）。
unsafe fn free_edit_caret() {
    use std::sync::atomic::Ordering;
    let old = EDIT_CARET_BMP.swap(0, Ordering::SeqCst);
    if old != 0 {
        DeleteObject(old);
    }
}

/// 本程序当前是不是前台（`WM_ACTIVATEAPP` 写、消息循环读）。
///
/// **为什么是"写标记 + 事后读"而不是在消息处理里直接干**：
/// `WM_ACTIVATEAPP` 有可能在 `SetFocus` / `SetForegroundWindow` 里**同步**回到
/// `wnd_proc`，而那些调用点（`start_text`）正握着 `CTX` 锁 —— 在里面再 `lock()`
/// 就是自锁死。标记法把处置挪到"锁已释放"的消息循环里，和 Enter/Esc 那条并排。
static APP_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Esc 这一刻是不是还按着（`< 0` = 当前按下）。
///
/// 用来守「**不许在键按着的时候销毁焦点窗口 / 搬焦点**」这条时序红线：
/// 那样做，系统会把这一记仍按着的键补投一次给新焦点窗口（E2E 用例 16 二轮，
/// 详见 `Ctx::esc_closes_editor`）。返回真正键态，所以调用点都能被单测替换掉。
fn esc_key_down() -> bool {
    unsafe { GetAsyncKeyState(0x1B) < 0 }
}

/* ==================== 长截图期间的鼠标独占（0.6.17 三轮） ====================

   owner 的原话：「应该只能滚动才对，其他都不能操作」。`WS_EX_TRANSPARENT` 是
   **整窗**让出鼠标的：滚轮确实穿到了底下那个页面（这是我们要的），但**点击也一起
   穿过去了** —— 于是用户点一下就把前台交给了底下那个窗口：焦点一走，Esc / Ctrl+S
   全部投给别人，用户看到的就是"卡死 + 快捷键失效"（真机两轮复现）。

   窗口级样式没有"只让滚轮穿透"这种档位，所以这里改用**低级鼠标钩子**
   （`WH_MOUSE_LL`）把它精确切开：
   · 按下 / 抬起（左中右）→ **一律吞掉**（`return 1`），底下窗口收不到，前台不会跑；
   · 滚轮 / 移动 → 放行（`CallNextHookEx`），页面照常滚、光标照常动。

   成对纪律（这条比一般样式更狠：**钩子不摘 = 整个系统的鼠标按键全废**）：
   · 装：`long_live_start`；摘：`long_live_stop`（`exit_long` / `drop_long` 都会走到）；
   · `HOOK_ACTIVE` 是给钩子回调看的开关，**先清它再摘钩子**；
   · 进程退出时系统会自动摘（这是最后一道保险，不能当设计依赖）。

   ⚠️ 钩子回调里**绝不碰 `CTX` 锁**：钩子是在我们自己的 UI 线程泵消息时被调的，
   而那时线程可能正持有锁（`long_live_tick` 全在锁内）。所以回调只做两件事 ——
   把按钮/坐标写进静态量、`PostMessage` 叫醒主循环；真正的分派在
   `wnd_proc` 的 `WM_APP_LONGCLICK` 里、锁是干净的。

   ⚠️ 回调必须**尽快返回**：系统对低级钩子有 `LowLevelHooksTimeout`（默认 300ms），
   超时就跳过我们 —— 那一下点击就会漏到底下窗口。这里只有几次原子写，不会超。
*/

/// 低级鼠标钩子的句柄（0 = 没装）。
static MOUSE_HOOK: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// 钩子开关：**只有长截图期间为 true**，其余时间回调立刻放行。
static HOOK_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 钩子抓到的那一下：0 = 没有，1/2/3 = 左/右/中键按下。
static HOOK_BTN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// 钩子抓到的那一下的屏幕坐标。
static HOOK_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static HOOK_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// 钩子回调叫醒主循环用的私有消息（`WM_APP` 之上，本文件没有别的 `WM_APP` 用户）。
const WM_APP_LONGCLICK: u32 = 0x8001;

const WH_MOUSE_LL: i32 = 14;
const LL_M_DOWN: [u32; 3] = [0x0201, 0x0204, 0x0207]; // 左 / 右 / 中 按下
const LL_M_UP: [u32; 3] = [0x0202, 0x0205, 0x0208]; // 左 / 右 / 中 抬起

#[repr(C)]
struct MsllHookStruct {
    pt: PointI,
    mouse_data: u32,
    flags: u32,
    time: u32,
    extra: usize,
}

type HookProc = unsafe extern "system" fn(i32, usize, isize) -> isize;

extern "system" {
    fn SetWindowsHookExW(id: i32, proc: Option<HookProc>, hmod: isize, tid: u32) -> isize;
    fn UnhookWindowsHookEx(h: isize) -> i32;
    fn CallNextHookEx(h: isize, code: i32, wp: usize, lp: isize) -> isize;
}

/// 低级鼠标钩子：长截图期间吞掉所有按键，只放行滚轮与移动。
unsafe extern "system" fn mouse_hook(code: i32, wp: usize, lp: isize) -> isize {
    use std::sync::atomic::Ordering;
    if code < 0 || !HOOK_ACTIVE.load(Ordering::SeqCst) {
        return CallNextHookEx(0, code, wp, lp);
    }
    let m = wp as u32;
    if let Some(i) = LL_M_DOWN.iter().position(|&v| v == m) {
        let ms = &*(lp as *const MsllHookStruct);
        HOOK_X.store(ms.pt.x, Ordering::SeqCst);
        HOOK_Y.store(ms.pt.y, Ordering::SeqCst);
        HOOK_BTN.store(i as u32 + 1, Ordering::SeqCst);
        /* 吞掉之后系统不会再给任何窗口发消息 —— 主循环会睡死，所以必须自己叫醒它。
           110ms 后那条抓帧定时器也能兜住，但点按钮要等 110ms 才响应，手感是"迟钝"。 */
        let h = CUR.load(Ordering::SeqCst);
        if h != 0 {
            PostMessageW(h, WM_APP_LONGCLICK, 0, 0);
        }
        return 1;
    }
    if LL_M_UP.iter().any(|&v| v == m) {
        /* 抬起也要吞：只吞按下不吞抬起的话，底下窗口会收到"抬起但没有按下"的怪序列
           （有的控件会停在按下态，或者干脆判定成拖拽）。 */
        return 1;
    }
    CallNextHookEx(0, code, wp, lp)
}

/// 装上鼠标钩子（长截图开始时）。**幂等**：已经装过就直接返回。
///
/// 装失败（返回 0）时必须把 `HOOK_ACTIVE` 关回去 —— 否则"以为在吞、其实没吞"，
/// 行为与不装时完全一样却看不出来，排查时会绕很大一圈。
#[cfg(not(test))]
unsafe fn long_hook_on() {
    use std::sync::atomic::Ordering;
    if MOUSE_HOOK.load(Ordering::SeqCst) != 0 {
        HOOK_ACTIVE.store(true, Ordering::SeqCst);
        return;
    }
    HOOK_BTN.store(0, Ordering::SeqCst);
    let h = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), GetModuleHandleW(std::ptr::null()), 0);
    if h != 0 {
        MOUSE_HOOK.store(h, Ordering::SeqCst);
        HOOK_ACTIVE.store(true, Ordering::SeqCst);
    } else {
        HOOK_ACTIVE.store(false, Ordering::SeqCst);
        crate::log_runtime_opt("[long] mouse hook FAIL：装不上，点击不会被拦住");
    }
}

/// 摘掉鼠标钩子。**幂等**，可以在任何收尾路径上重复调（`deliver_to` / `exit_long` /
/// `run()` 的善后都会来一遍）—— 这条必须比别的地方更狠：钩子没摘 = 整个系统的
/// 鼠标按键全部失效，那比任何截图 bug 都严重。
///
/// 顺序：**先关开关再摘钩子**。反过来的话，摘掉那一瞬间若有一记点击正在回调里，
/// 会走到 `CallNextHookEx` 之外的分支去（虽然无害，但逻辑上要保证"开关关了就一定放行"）。
#[cfg(not(test))]
unsafe fn long_hook_off() {
    use std::sync::atomic::Ordering;
    HOOK_ACTIVE.store(false, Ordering::SeqCst);
    HOOK_BTN.store(0, Ordering::SeqCst);
    let h = MOUSE_HOOK.swap(0, Ordering::SeqCst);
    if h != 0 {
        UnhookWindowsHookEx(h);
    }
}

#[cfg(test)]
unsafe fn long_hook_on() {}
#[cfg(test)]
unsafe fn long_hook_off() {}

/// 把输入框的配色换成 `(ink, key)`，并把底刷换成键色刷。
///
/// 正常路径：`key` = 色键（会被抠成透明）；兜底路径：`key` = 不透明主题底
/// （`SetLayeredWindowAttributes` 失败时）。
///
/// 只由 `start_text` 调用（那时 `CTX` 锁在手上，但这里**不碰** `CTX`，所以安全）。
unsafe fn set_edit_colors(ink: u32, key: u32) {
    use std::sync::atomic::Ordering;
    EDIT_INK.store(ink, Ordering::SeqCst);
    EDIT_KEY.store(key, Ordering::SeqCst);
    let old = EDIT_BRUSH.swap(0, Ordering::SeqCst);
    if old != 0 {
        DeleteObject(old);
    }
    EDIT_BRUSH.store(CreateSolidBrush(rgb(key)), Ordering::SeqCst);
}

/// 该点在**浮层 / 卡片**上吗（滚轮压在它们身上不该顺手改线宽）。
///
/// 与 `over_ui` 的差别就是这次修复的核心：**主条与二级条不在里面** ——
/// 那两处正是 owner 说的"滚轮会卡住"的位置（选区正下方，手最容易停的地方）。
fn wheel_over_float(c: &Ctx, x: i32, y: i32) -> bool {
    (c.menu_open && inside(c.menu, x, y))
        || (c.drop.is_some() && c.drop_rect[2] > 0 && inside(c.drop_rect, x, y))
        || (c.sub_open.is_some() && c.sub[2] > 0 && inside(c.sub, x, y))
        /* 「更多」面板：它本身写着字、有模态语义 —— 滚过它不许顺手改线宽 */
        || (c.more_open && c.more[2] > 0 && inside(c.more, x, y))
        || (c.hint[2] > 0 && inside(c.hint, x, y))
        /* AM-C1：内嵌取色面板是有交互的浮层 —— 在它上面滚轮不许顺手改线宽 */
        || (c.color_open && c.color_panel[2] > 0 && inside(c.color_panel, x, y))
        || inside(c.keys, x, y)
}

fn cls() -> &'static [u16] {
    // "AMSnipNative\0"
    &[
        65, 77, 83, 110, 105, 112, 78, 97, 116, 105, 118, 101, 0,
    ]
}

/* ---------------- 小工具 ---------------- */

/* ---------- 几何（图标抗锯齿用） ---------- */

/// 点到线段的最短距离
fn dist_seg(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let (vx, vy) = (x1 - x0, y1 - y0);
    let (wx, wy) = (px - x0, py - y0);
    let l2 = vx * vx + vy * vy;
    let t = if l2 <= 1e-6 {
        0.0
    } else {
        ((wx * vx + wy * vy) / l2).clamp(0.0, 1.0)
    };
    let dx = px - (x0 + t * vx);
    let dy = py - (y0 + t * vy);
    (dx * dx + dy * dy).sqrt()
}

/// 射线法判断点是否在多边形内（4×4 超采样用，不做边界特判）
fn point_in_poly(px: f32, py: f32, pts: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = pts.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if (yi > py) != (yj > py) {
            let x_int = (xj - xi) * (py - yi) / (yj - yi) + xi;
            if px < x_int {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/* ---------------- SVG 图标引擎 ----------------

   owner 2026-11-21 给了 `screenshot-toolbar-v2/`（24 个 20×20 图标、stroke 1.6、
   圆头圆角），要求「icon 用里面的」。上一版是 `icon_px` 里逐个 `match` 手绘近似，
   密度和语义都追不上原稿；这一版直接解析原型里的 SVG path，用已有的覆盖率原语
   描边/填充 —— 等于原样复刻，改图标只改下面 `ICONS` 里的字符串。

   只实现图标用到的命令：M L H V C S Q T A Z（大写绝对 / 小写相对）。
   曲线按 12 段采样、弧线按 7.5° 采样：20px 下看不出折线感，
   但省掉贝塞尔 flatness 与 SVG 的完整命令集。 */

/// 读一个 SVG 数字（跳过空白/逗号，支持符号、小数、指数）
fn svg_num(cs: &[char], i: &mut usize) -> f32 {
    let ws = |c: char| c == ' ' || c == ',' || c == '\n' || c == '\r' || c == '\t';
    while *i < cs.len() && ws(cs[*i]) {
        *i += 1;
    }
    let start = *i;
    if *i < cs.len() && (cs[*i] == '-' || cs[*i] == '+') {
        *i += 1;
    }
    while *i < cs.len() && cs[*i].is_ascii_digit() {
        *i += 1;
    }
    if *i < cs.len() && cs[*i] == '.' {
        *i += 1;
        while *i < cs.len() && cs[*i].is_ascii_digit() {
            *i += 1;
        }
    }
    if *i < cs.len() && (cs[*i] == 'e' || cs[*i] == 'E') {
        *i += 1;
        if *i < cs.len() && (cs[*i] == '-' || cs[*i] == '+') {
            *i += 1;
        }
        while *i < cs.len() && cs[*i].is_ascii_digit() {
            *i += 1;
        }
    }
    cs[start..*i]
        .iter()
        .collect::<String>()
        .parse::<f32>()
        .unwrap_or(0.0)
}

/// 三次贝塞尔采样（`t` 从 0 到 1，含终点，不含起点）
fn svg_cubic(out: &mut Vec<(f32, f32)>, p0: (f32, f32), c1: (f32, f32), c2: (f32, f32), p1: (f32, f32)) {
    let n = 12;
    for k in 1..=n {
        let t = k as f32 / n as f32;
        let u = 1.0 - t;
        let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
        out.push((
            a * p0.0 + b * c1.0 + c * c2.0 + d * p1.0,
            a * p0.1 + b * c1.1 + c * c2.1 + d * p1.1,
        ));
    }
}

/// 二次贝塞尔采样
fn svg_quad(out: &mut Vec<(f32, f32)>, p0: (f32, f32), c: (f32, f32), p1: (f32, f32)) {
    let n = 10;
    for k in 1..=n {
        let t = k as f32 / n as f32;
        let u = 1.0 - t;
        out.push((
            u * u * p0.0 + 2.0 * u * t * c.0 + t * t * p1.0,
            u * u * p0.1 + 2.0 * u * t * c.1 + t * t * p1.1,
        ));
    }
}

/// 椭圆弧端点参数化 → 圆心参数化，再按角度采样（SVG 规范 F.6.5，`phi` 恒为 0）
fn svg_arc(
    out: &mut Vec<(f32, f32)>,
    x1: f32,
    y1: f32,
    rx: f32,
    ry: f32,
    large: bool,
    sweep: bool,
    x2: f32,
    y2: f32,
) {
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if rx < 1e-4 || ry < 1e-4 {
        out.push((x2, y2));
        return;
    }
    let dx2 = (x1 - x2) * 0.5;
    let dy2 = (y1 - y2) * 0.5;
    let lam = dx2 * dx2 / (rx * rx) + dy2 * dy2 / (ry * ry);
    if lam > 1.0 {
        let s = lam.sqrt();
        rx *= s;
        ry *= s;
    }
    let sign = if large != sweep { 1.0 } else { -1.0 };
    let num = rx * rx * ry * ry - rx * rx * dy2 * dy2 - ry * ry * dx2 * dx2;
    let den = rx * rx * dy2 * dy2 + ry * ry * dx2 * dx2;
    let co = if den < 1e-9 {
        0.0
    } else {
        sign * (num.max(0.0) / den).sqrt()
    };
    let cxp = co * rx * dy2 / ry;
    let cyp = -co * ry * dx2 / rx;
    let cx = cxp + (x1 + x2) * 0.5;
    let cy = cyp + (y1 + y2) * 0.5;
    let ux = (dx2 - cxp) / rx;
    let uy = (dy2 - cyp) / ry;
    let vx = (-dx2 - cxp) / rx;
    let vy = (-dy2 - cyp) / ry;
    let th1 = uy.atan2(ux);
    let mut dth = (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    if !sweep && dth > 0.0 {
        dth -= std::f32::consts::TAU;
    } else if sweep && dth < 0.0 {
        dth += std::f32::consts::TAU;
    }
    let n = ((dth.abs() / (std::f32::consts::PI / 24.0)).ceil() as i32).clamp(2, 96);
    for k in 1..=n {
        let t = th1 + dth * (k as f32 / n as f32);
        out.push((cx + rx * t.cos(), cy + ry * t.sin()));
    }
}

/// 把一条 SVG path 拆成若干折线子路径（viewBox 原始坐标，未缩放）
fn svg_polys(d: &str) -> Vec<Vec<(f32, f32)>> {
    let cs: Vec<char> = d.chars().collect();
    let mut i = 0usize;
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    let mut polys: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut cur: Vec<(f32, f32)> = Vec::new();
    let mut prev_c: Option<(f32, f32)> = None;
    let mut prev_q: Option<(f32, f32)> = None;
    let mut last = 'M';
    while i < cs.len() {
        while i < cs.len() && (cs[i] == ' ' || cs[i] == ',' || cs[i] == '\n' || cs[i] == '\r' || cs[i] == '\t') {
            i += 1;
        }
        if i >= cs.len() {
            break;
        }
        let raw = cs[i];
        let c = if raw.is_ascii_alphabetic() {
            i += 1;
            last = raw;
            raw
        } else {
            last
        };
        let rel = c.is_ascii_lowercase();
        let up = c.to_ascii_uppercase();
        let (px, py) = (x, y);
        match up {
            'M' => {
                let dx = svg_num(&cs, &mut i);
                let dy = svg_num(&cs, &mut i);
                let (nx, ny) = if rel { (px + dx, py + dy) } else { (dx, dy) };
                if cur.len() > 1 {
                    polys.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                cur.push((nx, ny));
                x = nx;
                y = ny;
                sx = nx;
                sy = ny;
                prev_c = None;
                prev_q = None;
                /* M 后面跟的裸坐标是隐式 L */
                last = if rel { 'l' } else { 'L' };
            }
            'L' => {
                let dx = svg_num(&cs, &mut i);
                let dy = svg_num(&cs, &mut i);
                let (nx, ny) = if rel { (px + dx, py + dy) } else { (dx, dy) };
                cur.push((nx, ny));
                x = nx;
                y = ny;
                prev_c = None;
                prev_q = None;
            }
            'H' => {
                let dx = svg_num(&cs, &mut i);
                let nx = if rel { px + dx } else { dx };
                cur.push((nx, y));
                x = nx;
                prev_c = None;
                prev_q = None;
            }
            'V' => {
                let dy = svg_num(&cs, &mut i);
                let ny = if rel { py + dy } else { dy };
                cur.push((x, ny));
                y = ny;
                prev_c = None;
                prev_q = None;
            }
            'C' => {
                let (mut c1x, mut c1y) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                let (mut c2x, mut c2y) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                let (mut ex, mut ey) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                if rel {
                    c1x += px;
                    c1y += py;
                    c2x += px;
                    c2y += py;
                    ex += px;
                    ey += py;
                }
                svg_cubic(&mut cur, (px, py), (c1x, c1y), (c2x, c2y), (ex, ey));
                prev_c = Some((c2x, c2y));
                prev_q = None;
                x = ex;
                y = ey;
            }
            'S' => {
                let (c2x, c2y) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                let (ex, ey) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                let (mut c2x, mut c2y, mut ex, mut ey) = (c2x, c2y, ex, ey);
                if rel {
                    c2x += px;
                    c2y += py;
                    ex += px;
                    ey += py;
                }
                let c1 = match prev_c {
                    Some((qx, qy)) => (2.0 * px - qx, 2.0 * py - qy),
                    None => (px, py),
                };
                svg_cubic(&mut cur, (px, py), c1, (c2x, c2y), (ex, ey));
                prev_c = Some((c2x, c2y));
                prev_q = None;
                x = ex;
                y = ey;
            }
            'Q' => {
                let (cx, cy) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                let (ex, ey) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                let (mut cx, mut cy, mut ex, mut ey) = (cx, cy, ex, ey);
                if rel {
                    cx += px;
                    cy += py;
                    ex += px;
                    ey += py;
                }
                svg_quad(&mut cur, (px, py), (cx, cy), (ex, ey));
                prev_q = Some((cx, cy));
                prev_c = None;
                x = ex;
                y = ey;
            }
            'T' => {
                let (ex, ey) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                let (mut ex, mut ey) = (ex, ey);
                if rel {
                    ex += px;
                    ey += py;
                }
                let c = match prev_q {
                    Some((qx, qy)) => (2.0 * px - qx, 2.0 * py - qy),
                    None => (px, py),
                };
                svg_quad(&mut cur, (px, py), c, (ex, ey));
                prev_q = Some(c);
                prev_c = None;
                x = ex;
                y = ey;
            }
            'A' => {
                let rx = svg_num(&cs, &mut i);
                let ry = svg_num(&cs, &mut i);
                let _rot = svg_num(&cs, &mut i);
                let laf = svg_num(&cs, &mut i) != 0.0;
                let sf = svg_num(&cs, &mut i) != 0.0;
                let (ex, ey) = (svg_num(&cs, &mut i), svg_num(&cs, &mut i));
                let (ex, ey) = if rel { (px + ex, py + ey) } else { (ex, ey) };
                svg_arc(&mut cur, px, py, rx, ry, laf, sf, ex, ey);
                prev_c = None;
                prev_q = None;
                x = ex;
                y = ey;
            }
            'Z' => {
                if !cur.is_empty() {
                    cur.push((sx, sy));
                    polys.push(std::mem::take(&mut cur));
                }
                x = sx;
                y = sy;
                prev_c = None;
                prev_q = None;
            }
            _ => {
                /* 未知命令：吞一个数字避免死循环 */
                let _ = svg_num(&cs, &mut i);
            }
        }
        /* 没有新命令字母时 `last` 保持，下一轮按同一命令继续读参数 */
        if last == 'Z' || last == 'z' {
            last = 'M';
        }
    }
    if cur.len() > 1 {
        polys.push(cur);
    }
    polys
}

fn rgb(c: u32) -> u32 {
    // 0xRRGGBB → COLORREF(0x00BBGGRR)
    ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}

/* ---------------- 图标表（照抄 `screenshot-toolbar-v2/index.html` 的 ICONS） ----------------

   每个部件是 `(模式, 透明度, path)`：
     0 = 描边（stroke 1.6 / viewBox 单位，圆头圆角）
     1 = 填充
     2 = 虚线描边（dash 1.6、gap 3.2，只给 `blur` 用）

   原稿里的 `<rect>` / `<ellipse>` / `<circle>` 已展开成等价 path ——
   引擎只认 path，少一套分支。24×24 viewBox，实际渲染 size（默认 20）。 */

/// r=8 的圆（check / cross / sticker / badge 共用）
const IC_CIRCLE8: &str = "M4 12A8 8 0 1 0 20 12A8 8 0 1 0 4 12Z";

/* ---------------- 图标描边宽度（AM-0004 R3） ----------------

   **全屏唯一的一个值。** 不再随图标框等比缩放（旧口径 `1.6 * size/24` 在 20px 下是
   1.333、16px 下 1.067、12px 下 0.800 —— 同一块屏上**三种粗细并存**，这是"图标看着不齐"
   的头号原因，也是 owner 报"发虚"的实质）。

   也不做"按尺寸分档（1.5 / 1.35 / 1.2）"：那仍然是一屏三种，只是差距小一点。

   为什么是 1.5：20px 图标在 1.5px 下相对线宽 7.5%，与旧的 1.33px（6.65%）几乎等重 ——
   主条看起来不变；而 15px 的菜单图标从 1.07 提到 1.5，正是把"发虚"修掉的那一下。

   ⚠️ 改这一个数 = 全屏同变（仍然只有一种粗细）。回落方案见设计 §3.4：真机上若 15px 的
   ▸ 仍糊，整体降到 **1.35**，并把这件事写进证据 —— **不允许**改成分档。 */
const STROKE_PX: f32 = 1.5;

/// 保留函数形态只为两件事：① 让"只依赖尺寸、其实不依赖"这件事**可单测**（`stroke_px(20)
/// == stroke_px(12)` 是"同一屏只有一种粗细"的恒等式）；② 给唯一一个回落旋钮 ——
/// 改 `STROKE_PX` 一个数，全屏同变。
fn stroke_px(_size: f32) -> f32 {
    STROKE_PX
}

const ICONS: &[(&str, &[(u8, f32, &str)])] = &[
    /* ---- 17 个工具图标：按设计 §9.2 的 7 条规则重排，逐条改法见 §9.4 ----
       R1 栅格 24×24、不做像素对齐（`s = size/24` 与 `ox/oy` 一字未动）；
       R2 光学尺寸：描边中心线外接框**长边 14–18、短边 ≥12**；
       R5 部件 ≤3（每个部件 = 一次独立混合，部件越多边界越脏）；
       R6 填充只用一档 alpha 0.85（唯一例外 `fill` 的 0.5 是语义："半填充 = 填充开着"）。 */
    /* 重画：原来是"带长柄三角"，尾巴拖到 y=20.4（全表最长边 17.4 = 大小不齐的根源）。
       现在是**指针**：三角主体 + 短柄，12×16（窄长例外，见测试注释）。 */
    ("select", &[(0, 1.0, "M6 4L6 19L10.2 15.2L12.6 20L14.9 18.9L12.6 14.2L18 13.8Z")]),
    ("rect", &[(0, 1.0, "M6.4 5H17.6A2.2 2.2 0 0 1 19.8 7.2V16.8A2.2 2.2 0 0 1 17.6 19H6.4A2.2 2.2 0 0 1 4.2 16.8V7.2A2.2 2.2 0 0 1 6.4 5Z")]),
    ("ellipse", &[(0, 1.0, "M4 12A8 6.6 0 1 0 20 12A8 6.6 0 1 0 4 12Z")]),
    ("line", &[(0, 1.0, "M5 19L19 5")]),
    /* 箭头：照 `.workbuddy/s-left.png` 第 2 颗画成**折线箭头**（↗ 的尾巴是锯齿，
       不是一条直斜线）—— Snipaste 这一格是"趋势箭头"，不是几何直线。 */
    ("arrow", &[(0, 1.0, "M4 19l5-5 3.2 3.2L20 5.8 M14.2 5.8H20V11.6")]),
    /* 合并 2→1：笔杆与刃线同属"铅笔这一个人物"，分开画只是多一次混合。 */
    ("pen", &[(0, 1.0, "M4 20l4-.9L19.3 7.8a2.4 2.4 0 0 0-3.4-3.4L4.6 15.7z M14.4 6.6l3 3")]),
    /* 重画 + 放大：旧版 10.8×11.1 是全表最弱的一个（比 pen 小 30%）。
       新的是 15×15：**更粗的笔身 + 一条笔帽分界线**（靠"粗"与 pen 分家）。 */
    ("marker", &[
        (0, 1.0, "M4.5 19.5V14.7L14.7 4.5a3.4 3.4 0 0 1 4.8 4.8L9.3 19.5Z M13.1 7l3.9 3.9"),
        /* 笔尖那一颗实心圆点是"荧光笔"唯一的身份特征（实拍第 4 格左下角那颗） */
        (1, 0.85, "M5.7 16.4A1.9 1.9 0 1 0 9.5 16.4A1.9 1.9 0 1 0 5.7 16.4Z"),
    ]),
    /* 合并 3→1：上横 + 竖笔 + 短底座 = 一个 T（部件从 3 降到 1，边界只混一次）。 */
    ("text", &[(0, 1.0, "M4.5 5H19.5 M12 5V19 M8.5 19H15.5")]),
    /* 删掉底部横杠 3→2：圆 + 一个「1」。三层是拟物残留（底座在 20px 下只是一坨墨）。 */
    ("badge", &[
        (0, 1.0, IC_CIRCLE8),
        (0, 1.0, "M11.1 9.5L12.8 8.2V16"),
    ]),
    /* 重画：旧版主体与尖角连成一条闭合折线，20px 下尖角糊进主体。
       现在是 1.6 圆角主体 + **独立**的尾巴（两个部件，可分辨）。 */
    ("callout", &[
        (0, 1.0, "M6.1 4.5H17.9A1.6 1.6 0 0 1 19.5 6.1V14.9A1.6 1.6 0 0 1 17.9 16.5H6.1A1.6 1.6 0 0 1 4.5 14.9V6.1A1.6 1.6 0 0 1 6.1 4.5Z"),
        (0, 1.0, "M8.6 16.5L10.4 19.5L12.6 16.5"),
    ]),
    /* 重画：旧版 6 块（h=5/5/2），第三行只剩 1.7px，实际读成"两排点 + 一条线"。
       2×2 等大块才像马赛克，也与 `block`（一整块实心）形成对比。 */
    ("mosaic", &[(1, 0.85, "M4 4h7.2v7.2H4z M12.8 4H20v7.2h-7.2z M4 12.8h7.2V20H4z M12.8 12.8H20V20h-7.2z")]),
    /* 虚线圆环是它唯一的身份（全表唯一用虚线的图标）。内圆 alpha 0.55 → 0.85（R6：
       三档灰阶压在深浅两套底上表现不可控）。 */
    ("blur", &[
        (2, 1.0, "M4.4 12A7.6 7.6 0 1 0 19.6 12A7.6 7.6 0 1 0 4.4 12Z"),
        (0, 0.85, "M8.6 12A3.4 3.4 0 1 0 15.4 12A3.4 3.4 0 1 0 8.6 12Z"),
    ]),
    /* 调坐标：y 6–18 → 5–19（短边 12 → 14）。它必须与 mosaic 的"多块"对立 = 一整块。 */
    ("block", &[(1, 0.85, "M6.5 5H17.5A2 2 0 0 1 19.5 7V17A2 2 0 0 1 17.5 19H6.5A2 2 0 0 1 4.5 17V7A2 2 0 0 1 6.5 5Z")]),
    /* 合并两只眼 4→3（同一 `&str` 里两个子路径，仍各自填充，只是一次部件循环）。 */
    ("sticker", &[
        (0, 1.0, IC_CIRCLE8),
        (0, 1.0, "M9.2 13.6c.6 1 1.7 1.6 2.8 1.6s2.2-.6 2.8-1.6"),
        (1, 0.85, "M8.45 9.9A0.95 0.95 0 1 0 10.35 9.9A0.95 0.95 0 1 0 8.45 9.9Z M13.65 9.9A0.95 0.95 0 1 0 15.55 9.9A0.95 0.95 0 1 0 13.65 9.9Z"),
    ]),
    ("check", &[(0, 1.0, IC_CIRCLE8), (0, 1.0, "M8.4 12.2l2.5 2.5 4.7-5")]),
    /* 合并两条斜线 3→2：与 `close` 完全同写法（一个 `M` + 两条 `L`，同一部件）。 */
    ("cross", &[
        (0, 1.0, IC_CIRCLE8),
        (0, 1.0, "M9.2 9.2l5.6 5.6 M14.8 9.2l-5.6 5.6"),
    ]),
    ("image", &[
        (0, 1.0, "M6 5H18A2 2 0 0 1 20 7V17A2 2 0 0 1 18 19H6A2 2 0 0 1 4 17V7A2 2 0 0 1 6 5Z"),
        (0, 1.0, "M7.7 10A1.3 1.3 0 1 0 10.3 10A1.3 1.3 0 1 0 7.7 10Z"),
        (0, 1.0, "M5 17.2l4.5-4.5 3 3 2.8-2.8 3.7 3.7"),
    ]),
    /* `fill` 的 0.5 是 R6 的**明文例外**：它表示"填充开着"，是语义不是灰阶。 */
    ("fill", &[
        (0, 1.0, "M6.4 4.4H17.6A2 2 0 0 1 19.6 6.4V17.6A2 2 0 0 1 17.6 19.6H6.4A2 2 0 0 1 4.4 17.6V6.4A2 2 0 0 1 6.4 4.4Z"),
        (1, 0.5, "M4.4 12h15.2v5.6a2 2 0 0 1-2 2H6.4a2 2 0 0 1-2-2z"),
    ]),
    ("undo", &[
        (0, 1.0, "M4.5 9.5h9a4.3 4.3 0 0 1 0 8.6H8.4"),
        (0, 1.0, "M8 5.6L4.2 9.5L8 13.4"),
    ]),
    ("redo", &[
        (0, 1.0, "M19.5 9.5h-9a4.3 4.3 0 0 0 0 8.6h5.1"),
        (0, 1.0, "M16 5.6l3.8 3.9L16 13.4"),
    ]),
    ("copy", &[
        (0, 1.0, "M10.2 8.2H17.2A2 2 0 0 1 19.2 10.2V17.2A2 2 0 0 1 17.2 19.2H10.2A2 2 0 0 1 8.2 17.2V10.2A2 2 0 0 1 10.2 8.2Z"),
        (0, 1.0, "M15.6 5H6.6A1.6 1.6 0 0 0 5 6.6V15.6"),
    ]),
    ("save", &[
        (0, 1.0, "M5 5h9.4L19 9.6V19H5z"),
        (0, 1.0, "M8.4 5v4.6h6.8V5"),
        (0, 1.0, "M8.4 13H15.6V19H8.4Z"),
    ]),
    /* **本轮唯一新增的图标（第 31 条）**：`save` 整体缩到 0.82 倍（5–19 → 4.5–16）
       + 右下角一个斜箭头。为什么不新画一套：菜单里两行必须"看起来是一家人"（都是存盘），
       只差一个字面特征"另存到别处"。为什么在右下角：`undo`/`redo` 的箭头在左右、
       `share` 在右上，**右下角没有被任何现有图标占用**，同一面板里不会混淆。
       坐标换算：`p' = p * 0.82 + 0.4`（5→4.5、19→15.98）。 */
    ("saveas", &[
        (0, 1.0, "M4.5 4.5h7.71L15.98 8.27V15.98H4.5Z M7.29 4.5V8.27h5.58V4.5 M7.29 11.06H13.19V15.98H7.29Z"),
        (0, 1.0, "M14.4 16.2L19.6 19.6 M19.6 19.6H15.6 M19.6 19.6V15.6"),
    ]),
    ("pin", &[
        /* 图钉：宽帽子 + 短针（实拍是一颗 45° 斜放的图钉；正投影画法在 20px 下更容易读） */
        (0, 1.0, "M7.4 4h9.2l-1.6 4.4 3.2 3.2H5.8l3.2-3.2z"),
        (0, 1.0, "M12 11.6V19.6"),
    ]),
    ("ocr", &[
        (0, 1.0, "M4.6 8.4V5.6h2.8M16.6 5.6h2.8v2.8M19.4 15.6v2.8h-2.8M7.4 18.4H4.6v-2.8"),
        (0, 1.0, "M8.6 10.6h6.8M8.6 13.6h4.4"),
    ]),
    ("share", &[
        (0, 1.0, "M12 15.4V4.2"),
        (0, 1.0, "M8.4 7.8L12 4.2l3.6 3.6"),
        (0, 1.0, "M5.2 13.4v6.4h13.6v-6.4"),
    ]),
    ("close", &[(0, 1.0, "M6.4 6.4l11.2 11.2M17.6 6.4L6.4 17.6")]),
    /* 橡皮擦（Snipaste 主条第 7 格）：斜放的橡皮块 + 一条分界线。
       造型照 `.workbuddy/s-left.png` 的第 6 颗图标：左下是刃口、右上是擦头，
       中间那道斜线是"橡皮擦了半截"的特征线。 */
    ("eraser", &[
        (0, 1.0, "M6.2 20.4L15.6 11a2.3 2.3 0 0 1 3.2 0l1.2 1.2a2.3 2.3 0 0 1 0 3.2l-7.2 7.2H8.6z"),
        (0, 1.0, "M10.2 13.4l6 6"),
        (0, 1.0, "M6.2 20.4h5.4"),
    ]),
    ("chevron", &[(0, 1.0, "M6 9.5l6 6 6-6")]),
    ("chevronUp", &[(0, 1.0, "M6 14.5l6-6 6 6")]),
    /* AM-0003：二级入口的图标与右侧小箭头。
       「灵感板」= 一块板 + 两张小图。AM-0004：两张小图合并进同一条 `&str`
       （4 部件 → 3，R5 —— 这是全表最后一处超 3 的）。 */
    ("board", &[
        (0, 1.0, "M4 5.6h16v10.4H4z"),
        (1, 0.85, "M7 8.4h4.4v4.4H7z M13 8.4h4v2.4h-4z"),
        (0, 1.0, "M12 16v3.4"),
    ]),
    ("chevronRight", &[(0, 1.0, "M9.5 6l6 6-6 6")]),
    /* 第 33 条：「更多」格（主条第 16 格）。三个横排实心圆点 = "还有内容"的通用语汇。
       为什么不走 R2 的尺寸口径：它是**动作图标**（和 copy / save 一族），画在动作格里，
       不进 `TOOL_ICONS`（那 17 个才受"长边 14–18 / 短边 ≥12"约束）。
       一条 path 三个子路径 = 1 个部件（R5 达标），填充走 0.85（R6 达标）。 */
    ("more", &[(1, 0.85, "M4.5 12A1.5 1.5 0 1 0 7.5 12A1.5 1.5 0 1 0 4.5 12Z M10.5 12A1.5 1.5 0 1 0 13.5 12A1.5 1.5 0 1 0 10.5 12Z M16.5 12A1.5 1.5 0 1 0 19.5 12A1.5 1.5 0 1 0 16.5 12Z")]),
];

fn icon_parts(name: &str) -> &'static [(u8, f32, &'static str)] {
    for (n, p) in ICONS {
        if *n == name {
            return p;
        }
    }
    &[]
}




fn norm4(a: (i32, i32), b: (i32, i32)) -> [i32; 4] {
    [
        a.0.min(b.0),
        a.1.min(b.1),
        (a.0 - b.0).abs(),
        (a.1 - b.1).abs(),
    ]
}

fn inside(r: [i32; 4], x: i32, y: i32) -> bool {
    x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}

/// 插入图片的长边上限：屏幕短边的 80%。留出余量，图片才不会顶到屏幕边、
/// 也不会把选区外的工具栏挤得没处放。
fn img_cap_edge(sw: i32, sh: i32) -> u32 {
    ((sw.min(sh) as f32 * 0.8).round() as i32).max(1) as u32
}

/// 插入图片的落点：以点击处为**中心**，再夹进 `area`（选区或整屏）。
///
/// 图片的显示尺寸已经由 `am_core::imgops::fit_dims` 按 area / 长边上限算好，
/// 这里只负责摆放 —— 单独拆出来的原因是它可以脱离 GDI / 文件系统做纯单测，
/// 而"落点跑到选区外"正是这类功能最容易被忽略的回归。
fn image_place(w: i32, h: i32, cx: i32, cy: i32, area: [i32; 4]) -> [i32; 4] {
    let w = w.max(1);
    let h = h.max(1);
    let maxx = area[0] + area[2] - w;
    let maxy = area[1] + area[3] - h;
    let x = if maxx < area[0] {
        area[0]
    } else {
        (cx - w / 2).clamp(area[0], maxx)
    };
    let y = if maxy < area[1] {
        area[1]
    } else {
        (cy - h / 2).clamp(area[1], maxy)
    };
    [x, y, w, h]
}

/* ---------------- 取色器（放大镜） / 窗口识别 ----------------

   两块功能都只改原生层：`Snip.tsx` 是 A 方案失败时的回落，真机走不到，
   而且那边另一路在改，保持原样。

   坐标口径沿用本文件：**虚拟桌面物理像素**（客户区原点 = 虚拟桌面左上角）。
   放大镜取样直接读 `Ctx::base`（冻结帧的原始 BGRA），不读 `bits` ——
   后者已经压暗、画过标注，取到的颜色是"用户看到的假颜色"。

   8 倍、184×136 是照 `Snip.tsx` 的 `LOUPE` 口径（184/8=23、136/8=17，
   都是奇数，光标那一像素正好落在面板正中心，描边框才对得齐）。 */

const LOUPE_ZOOM: i32 = 8;
/// 放大镜显示区（取样 23×17 个源像素）
const LOUPE_W: i32 = 184;
const LOUPE_H: i32 = 136;
/// 面板内距（放大镜不能顶到圆角上）
const LOUPE_PAD: i32 = 6;
/// 放大镜下方：坐标 + 色块/色值
const LOUPE_INFO_H: i32 = 56;
/// 最底部两行提示（按 C / 按 Shift）
/// 放大镜底部的提示条高度。AM-0004：36（两行 12px）→ **20**（一行），
/// 面板因此从 196×240 变成 **196×224**。`loupe_panel_h()` 自动跟随，
/// `pick_tests::loupe_flips_and_stays_on_screen` 一行未改仍绿。
const LOUPE_HINT_H: i32 = 20;
/// 面板离屏幕边的硬留白
const LOUPE_MARGIN: i32 = 4;
/// 面板与光标的间距（放右下方；贴边时翻到左上方）
const LOUPE_OFFSET: i32 = 18;
/// 「单击」与「拖动」的分界（物理像素）。手抖几个像素仍然算单击。
const CLICK_SLOP: i32 = 5;

fn loupe_panel_w() -> i32 {
    LOUPE_W + LOUPE_PAD * 2
}

fn loupe_panel_h() -> i32 {
    LOUPE_PAD + LOUPE_H + LOUPE_INFO_H + LOUPE_HINT_H
}

/// `R, G, B`（owner 截图里的默认格式，如 `250, 250, 248`）
fn fmt_rgb(r: u8, g: u8, b: u8) -> String {
    format!("{r}, {g}, {b}")
}

/// `#RRGGBB`（Shift 切换后的格式，大写更符合设计稿）
fn fmt_hex(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// 把一个矩形夹进 `w × h` 的桌面；完全落在外面返回 None。
/// 窗口矩形来自 DWM，最大化窗口的边框会伸到屏幕外（常见 -8px），必须夹。
fn clamp_rect(r: [i32; 4], w: i32, h: i32) -> Option<[i32; 4]> {
    let x0 = r[0].max(0);
    let y0 = r[1].max(0);
    let x1 = (r[0] + r[2]).min(w);
    let y1 = (r[1] + r[3]).min(h);
    if x1 - x0 <= 0 || y1 - y0 <= 0 {
        None
    } else {
        Some([x0, y0, x1 - x0, y1 - y0])
    }
}

/// 单轴夹紧；屏幕比面板还小时（罕见）退化成居中偏 0，绝不 panic。
fn clamp_panel(v: i32, size: i32, total: i32) -> i32 {
    let hi = total - size - LOUPE_MARGIN;
    if hi < LOUPE_MARGIN {
        ((total - size) / 2).max(0)
    } else {
        v.clamp(LOUPE_MARGIN, hi)
    }
}

/// 放大镜面板矩形：默认在光标右下，右边/下边放不下就翻到左/上，最后夹进屏幕。
/// 纯函数，单测直接覆盖四角与翻转。
fn loupe_at(cx: i32, cy: i32, sw: i32, sh: i32) -> [i32; 4] {
    let (pw, ph) = (loupe_panel_w(), loupe_panel_h());
    let mut x = cx + LOUPE_OFFSET;
    let mut y = cy + LOUPE_OFFSET;
    if x + pw > sw - LOUPE_MARGIN {
        x = cx - LOUPE_OFFSET - pw;
    }
    if y + ph > sh - LOUPE_MARGIN {
        y = cy - LOUPE_OFFSET - ph;
    }
    [
        clamp_panel(x, pw, sw),
        clamp_panel(y, ph, sh),
        pw,
        ph,
    ]
}


fn lo(v: isize) -> i32 {
    (v & 0xFFFF) as i16 as i32
}
fn hi(v: isize) -> i32 {
    ((v >> 16) & 0xFFFF) as i16 as i32
}

/* ================ 指针（AM-0006） ================

   一张对照表（照 Snipaste 的手感）：

   | 场景                                     | 指针                       |
   |------------------------------------------|----------------------------|
   | 未选区 / 拖新选区 / 矩形椭圆箭头马赛克…   | `IDC_CROSS`                |
   | Select + 已在选区块内                     | `IDC_SIZEALL`              |
   | Select + 选区把手（8 个）                 | 按方向 `SIZENWSE/NESW/WE/NS` |
   | 文字（含输入框开着的那段时间）           | `IDC_IBEAM`                |
   | 铅笔 / 荧光笔 / 橡皮擦                    | 自定义单色小笔（笔尖热点）  |
   | 主条 / 二级条 / 下拉 / 菜单 / 提示卡       | `IDC_ARROW`                |

   **两条纪律**：
   ① 只在 `WM_SETCURSOR` 里决定（系统唯一认可的时机）；`WM_MOUSEMOVE` 只做
      "期望值变了才补一次"，否则每帧 `SetCursor` 会闪；
   ② 自定义光标**只建一次**（`CUR_HANDLES` 缓存）。每次移动建一个 = GDI 句柄泄漏。 */

/// 这一刻该用哪一支指针。**纯数据**：不含任何 GDI / Win32 调用，所以能逐格单测。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CursorKind {
    Arrow,
    Cross,
    SizeAll,
    SizeNWSE,
    SizeNESW,
    SizeWE,
    SizeNS,
    IBeam,
    /// 自定义：铅笔（热点在笔尖）
    Pen,
    /// 自定义：荧光笔（热点在笔尖）
    Marker,
    /// 自定义：橡皮擦（热点在中心）
    Eraser,
}

impl CursorKind {
    /// 下标：`CUR_HANDLES` 的槽位
    const fn idx(self) -> usize {
        match self {
            CursorKind::Arrow => 0,
            CursorKind::Cross => 1,
            CursorKind::SizeAll => 2,
            CursorKind::SizeNWSE => 3,
            CursorKind::SizeNESW => 4,
            CursorKind::SizeWE => 5,
            CursorKind::SizeNS => 6,
            CursorKind::IBeam => 7,
            CursorKind::Pen => 8,
            CursorKind::Marker => 9,
            CursorKind::Eraser => 10,
        }
    }
    /// 是不是需要 `CreateCursor` 自己画的那几支
    const fn is_custom(self) -> bool {
        matches!(
            self,
            CursorKind::Pen | CursorKind::Marker | CursorKind::Eraser
        )
    }
}

/// 每种指针的 handle 缓存（懒加载）。0 = 还没建。
static CUR_HANDLES: [std::sync::atomic::AtomicIsize; 11] = [
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
];

/// 自定义光标的设计坐标系：不管是 32×32 还是 48×48，形状都按这个尺寸画，
/// `cursor_mask` 再整体缩放 —— 高 DPI 下不会变成一颗糊掉的点。
const CUR_DESIGN: f32 = 32.0;

/// 自定义光标只有"黑 / 白 / 透明"三态（`CreateCursor` 就是单色的）
#[derive(Clone, Copy, PartialEq)]
enum Ink {
    /// 透明：露出下面的像素（AND=1 / XOR=0）
    Clear,
    /// 纯黑：掩码里 AND=0 / XOR=0
    Black,
    /// 纯白：掩码里 AND=0 / XOR=1
    White,
}

/// 一张已经光栅化好的单色光标掩码。
///
/// 两个平面都是"每行按 WORD 对齐"的 1bpp 位图 —— `CreateCursor` 只认这个版式，
/// 行尾不补齐的话整张图会斜着错位（32 宽正好 4 字节，所以平时看不出来，
/// 但系统光标尺寸一旦不是 32 就会暴露）。
struct CursorMask {
    and: Vec<u8>,
    xor: Vec<u8>,
    size: i32,
    hotspot: (i32, i32),
}

/// 把"设计坐标 → 墨色"的风向函数光栅化成掩码。
///
/// `ink(u, v)` 收到的是**设计坐标**（0..32），返回该像素该上什么色；
/// 光栅化时按 `size / CUR_DESIGN` 缩放，热点同理。
fn cursor_mask(ink: impl Fn(f32, f32) -> Ink, hotspot: (f32, f32), size: i32) -> CursorMask {
    let size = size.max(8);
    /* 每行补齐到 WORD：1bpp → (size + 15) / 16 个 WORD */
    let stride = ((size as usize + 15) / 16) * 2;
    let mut and = vec![0xFFu8; stride * size as usize];
    let mut xor = vec![0x00u8; stride * size as usize];
    let k = size as f32 / CUR_DESIGN;
    for py in 0..size {
        for px in 0..size {
            /* 取像素中心采样：按左上角采会整体偏半像素，32px 下描边就会一边粗一边细 */
            let u = (px as f32 + 0.5) / k;
            let v = (py as f32 + 0.5) / k;
            let (a_bit, x_bit) = match ink(u, v) {
                Ink::Clear => (true, false),
                Ink::Black => (false, false),
                Ink::White => (false, true),
            };
            let bit = 0x80u8 >> (px % 8);
            let o = py as usize * stride + (px / 8) as usize;
            if !a_bit {
                and[o] &= !bit;
            }
            if x_bit {
                xor[o] |= bit;
            }
        }
    }
    /* 热点必须夹进光标内（QA 复核后加）：`round()` 没有上下界，
       size=8 时 k=0.25、marker 的 (2.0, 30.0) 会算出 (1, 8) —— 而光标只有 8 行。
       `CreateCursor` 拿到非法热点会直接失败，然后 `build_custom_cursor` 静默退回箭头，
       界面上完全看不出是哪里错了。正常 32/48 不会触发，但这条边界没有理由留着。 */
    let hx = ((hotspot.0 * k).round() as i32).clamp(0, size - 1);
    let hy = ((hotspot.1 * k).round() as i32).clamp(0, size - 1);
    CursorMask {
        and,
        xor,
        size,
        hotspot: (hx, hy),
    }
}

/// 铅笔：从笔尖 `T` 沿 45° 到笔尾 `A` 的一支斜笔，笔尖 5px 是石墨黑。
///
/// 形状参数（半宽 / 锥长 / 笔杆箍）都是设计坐标里的常数 —— 改手感只改这里，
/// 不用碰掩码生成。
fn pen_ink(u: f32, v: f32) -> Ink {
    let t = (2.5f32, 29.5f32);
    let a = (25.5f32, 6.5f32);
    let (ax, ay) = (a.0 - t.0, a.1 - t.1);
    let len = (ax * ax + ay * ay).sqrt();
    let (ux, uy) = (ax / len, ay / len);
    let (px, py) = (u - t.0, v - t.1);
    /* along = 沿笔身走了多远（0 在笔尖）；perp = 离中轴多远 */
    let along = px * ux + py * uy;
    let perp = (px * uy - py * ux).abs();
    taper_ink(along, perp, len, 6.0, 3.3, 5.0, true)
}

/// 荧光笔：更短更胖、锥更短、笔头整段是黑的 —— 和铅笔一眼能分开。
fn marker_ink(u: f32, v: f32) -> Ink {
    let t = (2.0f32, 30.0f32);
    let a = (23.0f32, 9.0f32);
    let (ax, ay) = (a.0 - t.0, a.1 - t.1);
    let len = (ax * ax + ay * ay).sqrt();
    let (ux, uy) = (ax / len, ay / len);
    let (px, py) = (u - t.0, v - t.1);
    let along = px * ux + py * uy;
    let perp = (px * uy - py * ux).abs();
    taper_ink(along, perp, len, 4.0, 4.4, 7.5, false)
}

/// 铅笔 / 荧光笔共用的一段几何：锥形收尖 + 描边 + 可选笔杆箍。
fn taper_ink(
    along: f32,
    perp: f32,
    len: f32,
    taper: f32,
    half: f32,
    tip_black: f32,
    ferrule: bool,
) -> Ink {
    /* 落笔尖后面/笔尾后面一像素就出界，但描边那 1.5px 要留出来 */
    if along < -0.8 || along > len + 0.8 {
        return Ink::Clear;
    }
    /* 锥形：越靠笔尖越窄，0.9 是最小半宽（不然笔尖那一列像素会断掉） */
    let hw = if along < taper {
        0.9 + (half - 0.9) * (along.max(0.0) / taper)
    } else {
        half
    };
    if along >= 0.0 && along <= len && perp <= hw {
        if along < tip_black {
            return Ink::Black;
        }
        /* 笔杆末端一道箍：让它一眼是"笔"而不是一根斜杠 */
        if ferrule && along > len - 4.0 && along < len - 1.5 {
            return Ink::Black;
        }
        return Ink::White;
    }
    if perp <= hw + 1.5 {
        return Ink::Black;
    }
    Ink::Clear
}

/// 橡皮擦：斜 30° 的方块，热点在中心（照 Snipaste —— 擦的是光标底下的那一片）。
fn eraser_ink(u: f32, v: f32) -> Ink {
    const COS30: f32 = 0.866_025_4;
    const SIN30: f32 = 0.5;
    let (dx, dy) = (u - 16.0, v - 16.0);
    /* 旋到局部系：lx 沿长边 */
    let lx = dx * COS30 + dy * SIN30;
    let ly = -dx * SIN30 + dy * COS30;
    /* 到矩形的有向距离：<=0 在内部 */
    let d = (lx.abs() - 8.5).max(ly.abs() - 4.6);
    if d <= 0.0 {
        /* 有一窄条黑的隔断：橡皮 + 套子，比一整块白方块好认 */
        if (2.4..5.0).contains(&lx) {
            return Ink::Black;
        }
        return Ink::White;
    }
    if d <= 1.5 {
        return Ink::Black;
    }
    Ink::Clear
}

/// 造一支自定义光标（`CreateCursor`）。失败返回 0，调用方退回箭头。
fn build_custom_cursor(kind: CursorKind) -> isize {
    unsafe {
        /* 光标尺寸跟系统走（正常 32，放大镜/高 DPI 可能是 48） */
        let w = match GetSystemMetrics(SM_CXCURSOR) {
            n if n >= 8 => n,
            _ => 32,
        };
        let (ink, hot): (fn(f32, f32) -> Ink, (f32, f32)) = match kind {
            CursorKind::Pen => (pen_ink, (2.5, 29.5)),
            CursorKind::Marker => (marker_ink, (2.0, 30.0)),
            _ => (eraser_ink, (16.0, 16.0)),
        };
        let m = cursor_mask(ink, hot, w);
        let h = CreateCursor(
            GetModuleHandleW(std::ptr::null()),
            m.hotspot.0,
            m.hotspot.1,
            m.size,
            m.size,
            m.and.as_ptr(),
            m.xor.as_ptr(),
        );
        /* 建不出来就交回箭头：宁可没有自定义笔，也不能让 SetCursor(0) 把指针弄没 */
        if h == 0 {
            LoadCursorW(0, IDC_ARROW as *const u16)
        } else {
            h
        }
    }
}

/// 取某支指针的 handle。**首次调用才建**，之后直接读缓存 —— 这是防泄漏的关键：
/// `WM_MOUSEMOVE` 每帧都可能问一次，每次都建一个就是几千个 GDI 句柄。
fn cursor_handle(kind: CursorKind) -> isize {
    use std::sync::atomic::Ordering;
    let slot = &CUR_HANDLES[kind.idx()];
    let cached = slot.load(Ordering::SeqCst);
    if cached != 0 {
        return cached;
    }
    let h = unsafe {
        if kind.is_custom() {
            build_custom_cursor(kind)
        } else {
            let id = match kind {
                CursorKind::Arrow => IDC_ARROW,
                CursorKind::Cross => IDC_CROSS,
                CursorKind::SizeAll => IDC_SIZEALL,
                CursorKind::SizeNWSE => IDC_SIZENWSE,
                CursorKind::SizeNESW => IDC_SIZENESW,
                CursorKind::SizeWE => IDC_SIZEWE,
                CursorKind::SizeNS => IDC_SIZENS,
                _ => IDC_IBEAM,
            };
            LoadCursorW(0, id as *const u16)
        }
    };
    if h != 0 {
        slot.store(h, Ordering::SeqCst);
    }
    h
}

/// 把一次滚轮的原始 delta（±120 为一格）累加成"格"。
///
/// 返回 `(这一下折算出的格数, 剩下的余量)` —— 余量必须**跨消息**留着，
/// 见 `Ctx::wheel_acc` 的注释：不累加的话，报 15/30 的高分辨率滚轮要么一滚就飞，
/// 要么永远凑不满一格。抽成纯函数是为了能直接断言这条算术。
fn wheel_ticks(acc: i32, delta: i32) -> (i32, i32) {
    let total = acc + delta;
    let ticks = total / 120;
    (ticks, total - ticks * 120)
}

/// 选区把手的方向 → 指针。**唯一映射处**：绘制、命中、指针三处共用一张表。
/// 下标与 `handle_hit` 一致：0 左上 / 1 右上 / 2 左下 / 3 右下 /
/// 4 上中 / 5 下中 / 6 左中 / 7 右中。
fn handle_cursor(i: usize) -> CursorKind {
    match i {
        0 | 3 => CursorKind::SizeNWSE,
        1 | 2 => CursorKind::SizeNESW,
        4 | 5 => CursorKind::SizeNS,
        _ => CursorKind::SizeWE,
    }
}

/// 按把手下标算出缩放后的选区（**唯一实现**）。
///
/// 为什么抽出来：拖拽预览（`on_move`）与抬起落库（`on_up`）以前各写一份 match，
/// 加一个把手就要改两处 —— 漏一处就是"预览对、松手错"，而且这种错只在拖动时出现，
/// 静态读代码很难发现。
fn resize_sel(sel0: [i32; 4], i: usize, anchor: (i32, i32), cur: (i32, i32)) -> [i32; 4] {
    let mut r = sel0;
    let (x1, y1) = (sel0[0] + sel0[2], sel0[1] + sel0[3]);
    let dx = cur.0 - anchor.0;
    let dy = cur.1 - anchor.1;
    match i {
        /* 四角：两个轴一起动 */
        0 => {
            r[0] = sel0[0] + dx;
            r[1] = sel0[1] + dy;
            r[2] = x1 - r[0];
            r[3] = y1 - r[1];
        }
        1 => {
            r[1] = sel0[1] + dy;
            r[2] = cur.0 - sel0[0];
            r[3] = y1 - r[1];
        }
        2 => {
            r[0] = sel0[0] + dx;
            r[2] = x1 - r[0];
            r[3] = cur.1 - sel0[1];
        }
        3 => {
            r[2] = cur.0 - sel0[0];
            r[3] = cur.1 - sel0[1];
        }
        /* 四边中点：只动一个轴（另一轴锁死在 `sel0` 上） */
        4 => {
            r[1] = sel0[1] + dy;
            r[3] = y1 - r[1];
        }
        5 => {
            r[3] = cur.1 - sel0[1];
        }
        6 => {
            r[0] = sel0[0] + dx;
            r[2] = x1 - r[0];
        }
        _ => {
            r[2] = cur.0 - sel0[0];
        }
    }
    r
}

/// 每场会话只在**第一条**滚轮消息上留一行日志。
///
/// 为什么要它：owner 报"滚轮没法用"时，代码层面能想到的原因只有三类 ——
/// 消息没到（焦点）、到了但被 `over_ui` 吃掉、到了也改了但看不出来。
/// 后两类能靠读代码排除，第一类没法（覆盖层是 GDI + 消息循环，没有端到端测试），
/// 但 `runtime.log` 里**有没有这行**能一眼分开：
/// · 没有 `snip wheel first` → `WM_MOUSEWHEEL` 根本没进来（焦点 / 输入队列问题）；
/// · 有 → 消息到了，问题只可能在分派或反馈。
/// 只在第一条上打，正常使用不会把日志刷满。
static WHEEL_LOG_ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Ctx {
    fn put(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, a: f32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let o = ((y as usize) * (self.w as usize) + x as usize) * 4;
        unsafe {
            let p = self.bits.add(o);
            let k = a.clamp(0.0, 1.0);
            *p = ((*p as f32) * (1.0 - k) + (b as f32) * k) as u8;
            *p.add(1) = ((*p.add(1) as f32) * (1.0 - k) + (g as f32) * k) as u8;
            *p.add(2) = ((*p.add(2) as f32) * (1.0 - k) + (r as f32) * k) as u8;
        }
    }

    /// 以不透明度 `a` 把一个颜色混进 `bits`，**alpha 恒置 255**。
    ///
    /// 荧光笔专用（AM-0008）。它和 `put` 的唯一区别：混色走 `blend_over` 那一个公式
    /// （`put` 是截断、且不碰 alpha）。半透明的完整理由见 `MARKER_ALPHA` 的注释。
    fn put_blend(&mut self, x: i32, y: i32, c: u32, a: f32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let o = ((y as usize) * (self.w as usize) + x as usize) * 4;
        /* u32 是 0xRRGGBB，`bits` 的字节序是 B,G,R,A（见 `Ctx::put`） */
        let ink = [
            (c & 0xFF) as u8,
            ((c >> 8) & 0xFF) as u8,
            ((c >> 16) & 0xFF) as u8,
            255,
        ];
        unsafe {
            let p = self.bits.add(o);
            let out = blend_over([*p, *p.add(1), *p.add(2), *p.add(3)], ink, a);
            *p = out[0];
            *p.add(1) = out[1];
            *p.add(2) = out[2];
            *p.add(3) = out[3];
        }
    }

    /// 荧光笔的一笔：粗线 + **本笔内每像素只混一次** + 混完强制不透明。
    ///
    /// 为什么必须有"本笔去重"这一层：老写法（`pline_a` 按 alpha 混）是"沿 Bresenham
    /// 每步盖一个 lw×lw 的实心方章"，相邻两步重叠 lw-1 列 —— 同一个像素被混 lw 次，
    /// 0.40 的薄色当场堆成实心，折返 / 慢拖的地方还会出现深浅不一的斑块。
    /// 这里用 `marker_mask` 记"本笔已混过"，一笔之内同一像素只混一次；
    /// **不同的 `Op::Marker`（不同的笔）仍然各混一次**，所以"同一处涂两遍更深"
    /// 保留了下来（真荧光笔就是这样叠色的）。
    ///
    /// 形状与宽度档位和以前**逐像素一致**（方头方身、`marker_w` 换算），
    /// 这一版只改"混几次"和"混多少"，不改观感以外的几何。
    ///
    /// 遮罩收尾只清 `marker_touched` 里那些下标，不整屏 memset（4K 下 8MB/帧）。
    fn marker_stroke(&mut self, pts: &[(i32, i32)], c: u32, lw: i32) {
        if pts.is_empty() || self.w <= 0 || self.h <= 0 {
            return;
        }
        let n = (self.w as usize) * (self.h as usize);
        /* 两张表都 `take` 出来用：`marker_stamp` 要 `&mut self` 写像素，
           同时还要改遮罩 —— 从 `self` 里借是借不出来的（同一份 &mut）。 */
        let mut mask = std::mem::take(&mut self.marker_mask);
        if mask.len() != n {
            mask = vec![0u8; n];
        }
        let mut touched = std::mem::take(&mut self.marker_touched);
        touched.clear();

        let lw = lw.max(1);
        let h = lw / 2;
        let m = pts.len();
        /* 单点（点一下没动）也要留下一个圆点：当成一段零长线段画 */
        let segs = if m == 1 { 1 } else { m - 1 };
        for k in 0..segs {
            let (p0, p1) = if m == 1 { (pts[0], pts[0]) } else { (pts[k], pts[k + 1]) };
            let (x0, y0) = p0;
            let (x1, y1) = p1;
            /* 走法与 `pline_a` 完全相同（同一套 Bresenham + 方章），
               只是把每一步的 `put` 换成"本笔只混一次"的 `marker_stamp`。 */
            let dx = (x1 - x0).abs();
            let dy = (y1 - y0).abs();
            let sx = if x0 < x1 { 1 } else { -1 };
            let sy = if y0 < y1 { 1 } else { -1 };
            let mut err = dx - dy;
            let (mut x, mut y) = (x0, y0);
            loop {
                for yy in (y - h)..(y - h + lw) {
                    for xx in (x - h)..(x - h + lw) {
                        self.marker_stamp(xx, yy, c, &mut mask, &mut touched);
                    }
                }
                if x == x1 && y == y1 {
                    break;
                }
                let e2 = 2 * err;
                if e2 > -dy {
                    err -= dy;
                    x += sx;
                }
                if e2 < dx {
                    err += dx;
                    y += sy;
                }
            }
        }

        /* 收尾：把本笔碰过的标记全部清回 0（精确、不整屏清） */
        for i in &touched {
            if let Some(slot) = mask.get_mut(*i as usize) {
                *slot = 0;
            }
        }
        self.marker_mask = mask;
        touched.clear();
        self.marker_touched = touched;
    }

    /// 荧光笔的一次落笔：**同一个像素在一笔之内只混一次**（`mask` 去重）。
    ///
    /// `mask` / `touched` 是 `marker_stroke` `take` 出来的局部变量，不是 `self` 的字段 ——
    /// 这正是这里能写着 `&mut self, mask: &mut [u8]` 而不打架的原因。
    fn marker_stamp(&mut self, x: i32, y: i32, c: u32, mask: &mut [u8], touched: &mut Vec<u32>) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let i = (y as usize) * (self.w as usize) + x as usize;
        let Some(slot) = mask.get_mut(i) else {
            return;
        };
        if *slot != 0 {
            /* 本笔已经混过这个像素 —— 再混一次就是"斑块"的来源，直接跳过 */
            return;
        }
        *slot = 1;
        touched.push(i as u32);
        self.put_blend(x, y, c, MARKER_ALPHA);
    }

    /// 冻结图 → DIB；有选区则选区外压暗
    fn fill_base(&mut self) {
        let row = self.w as usize * 4;
        /* 亮区 = 已确认块 ∪ 当前选区（0.4.24 多框选）：并集内保持 100% 亮度，
           其余压暗。单块时与老行为逐像素等价。 */
        let mut lit: Vec<[i32; 4]> = self.areas.clone();
        if let Some(s) = self.sel {
            if !lit.contains(&s) {
                lit.push(s);
            }
        }
        lit.retain(|r| r[2] > 2 && r[3] > 2);
        if lit.is_empty() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.dim.as_ptr(),
                    self.bits,
                    (self.w as usize) * (self.h as usize) * 4,
                );
            }
        } else {
            for y in 0..self.h {
                let off = y as usize * row;
                /* 先整行压暗，再把落在亮区里的段从原始冻结图盖回来 */
                unsafe {
                    std::ptr::copy_nonoverlapping(self.dim.as_ptr().add(off), self.bits.add(off), row);
                }
                for r in &lit {
                    if y < r[1] || y >= r[1] + r[3] {
                        continue;
                    }
                    let l = (r[0].max(0) as usize) * 4;
                    let rr = ((r[0] + r[2]).min(self.w) as usize) * 4;
                    if rr > l {
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                self.base.as_ptr().add(off + l),
                                self.bits.add(off + l),
                                rr - l,
                            );
                        }
                    }
                }
            }
        }
        /* ---------- 0.6.12（owner ①）：贴图窗**不再**单独提亮 ----------

           0.6.x 这里有一段"压暗之后把 `keep` 里的矩形从原始冻结图盖回来"，
           目的是"截图时不把贴图压暗"。owner 0.6.12 的实机反馈正好相反：
           截图时**贴图窗没有像周围一样变灰**，屏幕上正好留着一块亮斑
           （他截图里用红箭头指的那块就是它）。

           两句话的差别在于"贴图该不该参与压暗"。现在按最新口径走：
           **贴图窗与桌面其它内容一视同仁**，一起压暗。
           那"贴图窗压在覆盖层之上怎么办"由 `TopmostGuard` 解决（会话开始时把本进程
           的 topmost 浮窗降到覆盖层之下）。两件事合起来才成立：
           只降 z 序、不提亮 → 贴图窗跟着变灰，而且盖不住覆盖层。 */
    }

    fn draw_ops(&mut self) {
        let ops = std::mem::take(&mut self.ops);
        for op in &ops {
            self.draw_op(op);
        }
        self.ops = ops;
    }

    fn draw_op(&mut self, op: &Op) {
        /* 标注也一律像素直绘。原因和工具栏一样：GDI 的 pen/brush 在这块 layered DIB 上
           会残留状态（同一批调用只有后一半生效），表现为"有的标注画不出来"。
           只有文字仍走 GDI —— 中文字形没法自己点像素。 */
        match op {
            Op::Rect(r, c, w, fill) => {
                if *fill {
                    self.pfill_a(r[0], r[1], r[0] + r[2], r[1] + r[3], *c, 0.20);
                }
                self.pframe(r[0], r[1], r[0] + r[2], r[1] + r[3], *w, *c)
            }
            Op::Ellipse(r, c, w, fill) => {
                let (cx, cy) = (r[0] + r[2] / 2, r[1] + r[3] / 2);
                if *fill {
                    self.fill_ellipse(cx, cy, r[2] / 2, r[3] / 2, *c, 0.20);
                }
                self.pellipse(cx, cy, r[2] / 2, r[3] / 2, *w, *c)
            }
            Op::Line(p0, p1, c, w) => self.pline(p0.0, p0.1, p1.0, p1.1, *w, *c),
            Op::Arrow(p0, p1, c, w, head, tail) => {
                /* 起点、终点直接用，方向由它们算 —— 别在这里套 norm4（见 `Op::Arrow` 的注释）。 */
                let (x0, y0) = *p0;
                let (x1, y1) = *p1;
                let (dx, dy) = ((x1 - x0) as f32, (y1 - y0) as f32);
                let len = (dx * dx + dy * dy).sqrt();
                /* **线身给装饰让位**（owner 2026-12-02：「尖头是钝的最难受」）。
                   老画法线身一路铺到端点，w×w 方头把三角尖顶平、从圆盘背面戳出去；
                   现在带装饰的那端先按 `shaft_backoff` 往回缩，方头藏进装饰里，
                   尖端只剩三角自己的一个像素宽（越粗越明显的问题就是它）。 */
                let (ux, uy) = if len > 1e-3 { (dx / len, dy / len) } else { (1.0, 0.0) };
                let mut b0 = shaft_backoff(*head, *w, len);
                let mut b1 = shaft_backoff(*tail, *w, len);
                /* 短线两端都有装饰时，退让量之和可能吃光线身：按比例压，
                   保住中间至少 2px 的线身（两端装饰允许互相贴住，不再强求分离）。 */
                let total = b0 + b1;
                if total > 0.0 && total > len - 2.0 {
                    let k = (((len - 2.0) / total).max(0.0));
                    b0 *= k;
                    b1 *= k;
                }
                let sx = (x0 as f32 + ux * b0).round() as i32;
                let sy = (y0 as f32 + uy * b0).round() as i32;
                let ex = (x1 as f32 - ux * b1).round() as i32;
                let ey = (y1 as f32 - uy * b1).round() as i32;
                self.pline(sx, sy, ex, ey, *w, *c);
                /* 方向：从线身指向端点。头用 `-(p1-p0)`、尾用 `(p1-p0)`（见 `end_shape`）。 */
                self.draw_arrow_end((x1, y1), (dx, dy), *w, *c, *tail);
                self.draw_arrow_end((x0, y0), (-dx, -dy), *w, *c, *head);
            }
            Op::Pen(p, c, w) => {
                for i in 1..p.len() {
                    self.pline(p[i - 1].0, p[i - 1].1, p[i].0, p[i].1, *w, *c);
                }
            }
            Op::Marker(p, c, w) => {
                /* 荧光笔 = 半透明粗线。半透明在**绘制这一刻**按 `MARKER_ALPHA` 混掉
                   （`marker_stroke`），不写进 `bits` 的 alpha —— 理由见 `MARKER_ALPHA`
                   的注释（ULW 上屏 + 导出都直接读 `bits`）。
                   `marker_stroke` 还负责"一笔之内每像素只混一次"，老写法在这里
                   逐段调 `pline_a` 会把重叠处混好几遍（浅色堆成实心 + 斑块）。 */
                self.marker_stroke(p, *c, *w);
            }
            Op::MosaicPath(pts, r) => {
                /* 画笔式马赛克：把路径经过的每个 10px 格子马赛克化。
                   HashSet 去重 —— 慢拖时点很密，同一格会被反复命中。 */
                let bs = 10i32;
                let mut seen = std::collections::HashSet::new();
                for (px, py) in pts {
                    let gx0 = (px - r).div_euclid(bs) * bs;
                    let gy0 = (py - r).div_euclid(bs) * bs;
                    let gx1 = (px + r).div_euclid(bs) * bs;
                    let gy1 = (py + r).div_euclid(bs) * bs;
                    let mut gy = gy0;
                    while gy <= gy1 {
                        let mut gx = gx0;
                        while gx <= gx1 {
                            if seen.insert((gx, gy)) {
                                self.mosaic(gx, gy, bs, bs);
                            }
                            gx += bs;
                        }
                        gy += bs;
                    }
                }
            }
            Op::BlurPath(pts, r) => {
                /* 画笔式模糊：沿路径逐点模糊一块 2r 见方的区域。
                   两点讲究：
                   ① **不做格子去重**（马赛克要按块对齐才去重），而是按"离上一个落笔点
                      够近就跳过"降采样 —— 模糊区域是圆的，按格去重会在拐角漏出一条缝；
                   ② 模糊读的是原始冻结图（`base`），幂等，所以重叠区域重复处理
                      不会越涂越糊，只是白费时间。 */
                let step = (*r / 2).max(3);
                let mut last: Option<(i32, i32)> = None;
                for (px, py) in pts {
                    if let Some((lx, ly)) = last {
                        if (px - lx).abs() + (py - ly).abs() < step {
                            continue;
                        }
                    }
                    last = Some((*px, *py));
                    self.blur_region(px - *r, py - *r, *r * 2, *r * 2);
                }
            }
            /* 色块遮挡：整块实心（不透明）。和 `Rect` 的 20% 填充区分开 ——
               那个是"标重点"，这个是"盖掉敏感信息"。 */
            Op::Block(r, c) => self.pfill(r[0], r[1], r[0] + r[2], r[1] + r[3], *c),
            Op::Stamp(x, y, c, k) => {
                let (cx, cy) = (*x as f32, *y as f32);
                self.pdisc_aa(cx, cy, 15.0, *c);
                let ink = 0xFFFFFFu32;
                match k {
                    Stamp::Check => {
                        self.pline_aa(cx - 6.2, cy + 0.6, cx - 1.8, cy + 5.0, 3.0, ink);
                        self.pline_aa(cx - 1.8, cy + 5.0, cx + 6.6, cy - 4.8, 3.0, ink);
                    }
                    Stamp::Cross => {
                        self.pline_aa(cx - 5.2, cy - 5.2, cx + 5.2, cy + 5.2, 3.0, ink);
                        self.pline_aa(cx + 5.2, cy - 5.2, cx - 5.2, cy + 5.2, 3.0, ink);
                    }
                    Stamp::Smiley => {
                        /* 贴纸先给一个笑脸：两个实心眼 + 一段下弯的嘴（折线拟合） */
                        self.pdisc_aa(cx - 4.6, cy - 3.4, 1.7, ink);
                        self.pdisc_aa(cx + 4.6, cy - 3.4, 1.7, ink);
                        let mut prev = (cx - 6.0, cy + 2.4);
                        for i in 1..=10 {
                            let t = i as f32 / 10.0;
                            let px = cx - 6.0 + 12.0 * t;
                            let py = cy + 2.4 + 4.6 * (t * std::f32::consts::PI).sin();
                            self.pline_aa(prev.0, prev.1, px, py, 2.4, ink);
                            prev = (px, py);
                        }
                    }
                }
            }
            Op::Callout(r, c, txt) => {
                /* 引线气泡：白底（92%）+ 当前色描边 + 左下引线尖 + 文字。
                   白底是必须的 —— 气泡里的字要压得住任意底图。 */
                let (x, y, w, h) = (r[0], r[1], r[2].max(24), r[3].max(24));
                self.pfill_round_a(x, y, x + w, y + h, 8, 0xFFFFFF, 0.93);
                self.pframe_aa(x as f32, y as f32, (x + w) as f32, (y + h) as f32, 2.0, *c);
                let tx = (x + 18) as f32;
                let ty = (y + h) as f32;
                self.ppoly_aa_a(
                    &[(tx, ty - 1.0), (tx + 18.0, ty - 1.0), (tx + 2.0, ty + 14.0)],
                    *c,
                    0.93,
                );
                self.ppoly_aa_a(
                    &[(tx + 1.5, ty), (tx + 15.5, ty), (tx + 2.8, ty + 10.5)],
                    0xFFFFFF,
                    0.93,
                );
                if !txt.is_empty() {
                    let u: Vec<u16> = txt.encode_utf16().collect();
                    let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
                    unsafe {
                        let f = CreateFontW(-16, 0, 0, 0, 400, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
                        let oldf = SelectObject(self.mem, f);
                        SetBkMode(self.mem, TRANSPARENT);
                        SetTextColor(self.mem, rgb(0x1B1F27));
                        let mut rc = RectPos {
                            left: x + 10,
                            top: y + 8,
                            right: x + w - 10,
                            bottom: y + h - 8,
                        };
                        /* DT_LEFT(0) | DT_TOP(0) | DT_WORDBREAK(0x10)：这几个常量没导进来，直接给值 */
                        DrawTextW(self.mem, u.as_ptr(), u.len() as i32, &mut rc, 0x10);
                        SelectObject(self.mem, oldf);
                        DeleteObject(f);
                    }
                }
            }
            Op::Mosaic(r) => self.mosaic(r[0], r[1], r[2], r[3]),
            Op::Blur(r) => self.blur_region(r[0], r[1], r[2], r[3]),
            Op::Number(x, y, n, c) => {
                /* 序号：实心圆 + 白字。圆用像素画（GDI 椭圆在这块 DIB 上不可靠），
                   数字只能走 GDI 文字。 */
                self.pdisc(*x, *y, 14, *c);
                self.pframe(*x - 14, *y - 14, *x + 14, *y + 14, 1, 0xFFFFFF);
                let txt: Vec<u16> = n.to_string().encode_utf16().collect();
                let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
                unsafe {
                    let f = CreateFontW(-20, 0, 0, 0, FW_BOLD, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
                    let old = SelectObject(self.mem, f);
                    SetBkMode(self.mem, TRANSPARENT);
                    SetTextColor(self.mem, 0xFFFFFF);
                    let mut rc = RectPos {
                        left: *x - 14,
                        top: *y - 13,
                        right: *x + 14,
                        bottom: *y + 13,
                    };
                    DrawTextW(
                        self.mem,
                        txt.as_ptr(),
                        txt.len() as i32,
                        &mut rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                    SelectObject(self.mem, old);
                    DeleteObject(f);
                }
            }
            Op::Text(s, x, y, c, st) => unsafe {
                let size = st.size;
                let tw = (s.chars().count() as i32 * size + 60).min(self.w);
                self.force_alpha(*x, *y - size - 4, *x + tw, *y + size + 8);
                /* 字体族、粗体、斜体全部来自 op 自己（见 `TextStyle` 的注释：
                   撤销重做搬的是 op，样式必须跟着 op 走） */
                let family: Vec<u16> = st.family.encode_utf16().chain(std::iter::once(0)).collect();
                let f = CreateFontW(
                    -size,
                    0,
                    if st.italic { 120 } else { 0 },
                    0,
                    if st.bold { FW_BOLD } else { FW_NORMAL },
                    if st.italic { 1 } else { 0 },
                    0,
                    0,
                    134,
                    0,
                    0,
                    4,
                    0,
                    family.as_ptr(),
                );
                let old = SelectObject(self.mem, f);
                SetBkMode(self.mem, TRANSPARENT);
                SetTextColor(self.mem, rgb(*c));
                let wide: Vec<u16> = s.encode_utf16().collect();
                let mut rc = RectPos {
                    left: *x,
                    top: *y,
                    right: self.w,
                    bottom: self.h,
                };
                DrawTextW(self.mem, wide.as_ptr(), wide.len() as i32, &mut rc, 0);
                self.force_alpha(*x, *y - size - 4, *x + tw, *y + size + 8);
                SelectObject(self.mem, old);
                DeleteObject(f);
            },
            Op::Erase(p, r) => self.erase_path(p, *r),
            Op::Image(im) => self.draw_image(im),
        }
    }

    /// 沿笔迹按半径还原冻结帧像素（橡皮擦的绘制本体）
    fn erase_path(&mut self, pts: &[(i32, i32)], r: i32) {
        let rr = r.max(1);
        if pts.is_empty() {
            return;
        }
        /* 采样步长 = 半径的一半：拖得快时相邻点可能隔十几像素，
           不插值就会擦成"一串断点"（用户看到的是虚线状的橡皮）。 */
        let step = (rr / 2).max(1);
        if pts.len() == 1 {
            self.erase_disc(pts[0].0, pts[0].1, rr);
            return;
        }
        for w in pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let dist = ((dx * dx + dy * dy) as f32).sqrt();
            let n = (dist / step as f32).ceil() as i32;
            let n = n.max(1);
            for k in 0..=n {
                let t = k as f32 / n as f32;
                self.erase_disc(a.0 + (dx as f32 * t) as i32, a.1 + (dy as f32 * t) as i32, rr);
            }
        }
    }

    /// 一个圆斑的还原。**只在已确认的选区块内**生效 ——
    /// 块外还原 base 会把压暗层擦出一个亮洞（那里本来就该是暗的）。
    fn erase_disc(&mut self, cx: i32, cy: i32, r: i32) {
        let region: Vec<[i32; 4]> = if !self.areas.is_empty() {
            self.areas.clone()
        } else {
            self.sel.into_iter().collect()
        };
        let row = self.w as usize * 4;
        let r2 = r * r;
        for y in (cy - r).max(0)..=(cy + r).min(self.h - 1) {
            for x in (cx - r).max(0)..=(cx + r).min(self.w - 1) {
                let (dx, dy) = (x - cx, y - cy);
                if dx * dx + dy * dy > r2 {
                    continue;
                }
                if !region.is_empty() && !region.iter().any(|a| inside(*a, x, y)) {
                    continue;
                }
                let o = y as usize * row + x as usize * 4;
                if o + 3 >= self.base.len() {
                    continue;
                }
                unsafe {
                    let src = self.base.as_ptr().add(o);
                    let (b, g, rr, _) = (*src, *src.add(1), *src.add(2), *src.add(3));
                    let d = self.bits.add(o);
                    *d = b;
                    *d.add(1) = g;
                    *d.add(2) = rr;
                    *d.add(3) = 255;
                }
            }
        }
    }

    /// 把一张已缩放到显示尺寸的 BGRA 图混进当前 DIB。
    ///
    /// 为什么不走 GDI 的 `StretchBlt`：像素已经按目标尺寸准备好了，再让 GDI
    /// 拉伸一遍等于二次采样（反而更糊），而且每次重绘都要建临时 DIB、拷一遍源像素。
    /// 这里直接按行写 `bits`，和标注的像素直绘同一条路径（GDI pen/brush 在这块
    /// layered DIB 上本来就有状态残留问题）；`a == 255` 走直拷快路。
    fn draw_image(&mut self, im: &ImgOp) {
        let (vw, vh) = (self.w, self.h);
        let stride = vw as usize * 4;
        let need = (im.w.max(0) as usize) * (im.h.max(0) as usize) * 4;
        if im.px.len() < need || im.w <= 0 || im.h <= 0 {
            return;
        }
        let px: &[u8] = im.px.as_slice();
        let x0 = im.x.max(0);
        let x1 = (im.x + im.w).min(vw);
        if x1 <= x0 {
            return;
        }
        let dy0 = im.y.max(0);
        let dy1 = (im.y + im.h).min(vh);
        for dy in dy0..dy1 {
            let sy = (dy - im.y) as usize;
            let src_row = sy * im.w as usize;
            let dst_row = dy as usize * stride;
            for x in x0..x1 {
                let sx = (x - im.x) as usize;
                let si = (src_row + sx) * 4;
                let (b, g, r, a) = (px[si], px[si + 1], px[si + 2], px[si + 3]);
                if a == 0 {
                    continue;
                }
                let di = dst_row + x as usize * 4;
                unsafe {
                    let d = self.bits.add(di);
                    if a == 255 {
                        *d = b;
                        *d.add(1) = g;
                        *d.add(2) = r;
                        *d.add(3) = 255;
                    } else {
                        let ia = 255u16 - a as u16;
                        let mix = |s: u8, dv: u8| -> u8 {
                            ((s as u16 * a as u16 + dv as u16 * ia) / 255) as u8
                        };
                        *d = mix(b, *d);
                        *d.add(1) = mix(g, *d.add(1));
                        *d.add(2) = mix(r, *d.add(2));
                        *d.add(3) = 255;
                    }
                }
            }
        }
    }

    /// 把一块区域的 alpha 强制拉满。
    /// 为什么要它：GDI 画抗锯齿文字（ClearType）时会把像素的 alpha 写成 0，
    /// 而我们的窗口是 AC_SRC_ALPHA 合成 —— 结果是文字看起来"半透明/发白"，
    /// 叠在浅色截图上几乎看不见（owner 2026-11-18 报的"文字看不清"）。
    fn force_alpha(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let (x0, y0) = (x0.max(0), y0.max(0));
        let (x1, y1) = (x1.min(self.w), y1.min(self.h));
        let mut y = y0;
        while y < y1 {
            let mut x = x0;
            while x < x1 {
                let o = (y as usize * self.w as usize + x as usize) * 4;
                unsafe {
                    *self.bits.add(o + 3) = 255;
                }
                x += 1;
            }
            y += 1;
        }
    }

    /// 实心圆（像素）
    fn pdisc(&mut self, cx: i32, cy: i32, r: i32, c: u32) {
        for dy in -r..=r {
            let dx = (((r * r - dy * dy) as f32).sqrt()) as i32;
            self.pfill(cx - dx, cy + dy, cx + dx + 1, cy + dy + 1, c);
        }
    }

    /// 高斯模糊的近似：横向 + 纵向各一趟箱式模糊。
    /// 两趟已经看不出"方块感"，三趟以上肉眼无差别，但每帧重绘都要重算，
    /// 所以停在两趟（拖拽预览时也不掉帧）。数据源同样是**原始冻结图**。
    fn blur_region(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let (x0, y0) = (x.max(0), y.max(0));
        let x1 = (x + w).min(self.w);
        let y1 = (y + h).min(self.h);
        let (bw, bh) = ((x1 - x0) as usize, (y1 - y0) as usize);
        if bw == 0 || bh == 0 {
            return;
        }
        let mut buf: Vec<[u8; 3]> = Vec::with_capacity(bw * bh);
        for yy in y0..y1 {
            for xx in x0..x1 {
                let o = (yy as usize * self.w as usize + xx as usize) * 4;
                unsafe {
                    let p = self.base.as_ptr().add(o);
                    buf.push([*p, *p.add(1), *p.add(2)]);
                }
            }
        }
        /* 模糊半径也跟滑块走（同一格控件管两种形态，符合实拍：马赛克格的切换
           只是换了"块化/模糊"的算法，强度是同一件事） */
        let r = (self.strength).clamp(1, 12);
        let mut tmp = vec![[0u8; 3]; bw * bh];
        // 横向
        for yy in 0..bh {
            for xx in 0..bw {
                let lo = (xx as i32 - r).max(0) as usize;
                let hi = ((xx as i32 + r) as usize).min(bw - 1);
                let (mut sr, mut sg, mut sb, mut n) = (0u32, 0u32, 0u32, 0u32);
                for k in lo..=hi {
                    let p = buf[yy * bw + k];
                    sr += p[0] as u32;
                    sg += p[1] as u32;
                    sb += p[2] as u32;
                    n += 1;
                }
                tmp[yy * bw + xx] = [(sr / n) as u8, (sg / n) as u8, (sb / n) as u8];
            }
        }
        // 纵向 → 写回
        for yy in 0..bh {
            let lo = (yy as i32 - r).max(0) as usize;
            let hi = ((yy as i32 + r) as usize).min(bh - 1);
            for xx in 0..bw {
                let (mut sr, mut sg, mut sb, mut n) = (0u32, 0u32, 0u32, 0u32);
                for k in lo..=hi {
                    let p = tmp[k * bw + xx];
                    sr += p[0] as u32;
                    sg += p[1] as u32;
                    sb += p[2] as u32;
                    n += 1;
                }
                let o = ((y0 as usize + yy) * self.w as usize + (x0 as usize + xx)) * 4;
                unsafe {
                    let q = self.bits.add(o);
                    *q = (sr / n) as u8;
                    *q.add(1) = (sg / n) as u8;
                    *q.add(2) = (sb / n) as u8;
                }
            }
        }
    }

    /// 马赛克：把区域按块取平均（数据源是**原始冻结图**，不是已经压暗的）
    ///
    /// 块大小 = `strength`（二级条滑块 1..10，默认 6）。以前写死 10 ——
    /// 有了滑块就必须真的连到渲染上，否则滑块只是个装饰。
    fn mosaic(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let bs = (self.strength * 2).clamp(4, 24);
        let mut by = 0;
        while by < h {
            let mut bx = 0;
            while bx < w {
                let (mut sr, mut sg, mut sb, mut n) = (0u32, 0u32, 0u32, 0u32);
                let (x0, y0) = (x + bx, y + by);
                for yy in y0..(y0 + bs).min(y + h) {
                    for xx in x0..(x0 + bs).min(x + w) {
                        if xx < 0 || yy < 0 || xx >= self.w || yy >= self.h {
                            continue;
                        }
                        let o = ((yy as usize) * (self.w as usize) + xx as usize) * 4;
                        unsafe {
                            let p = self.base.as_ptr().add(o);
                            sb += *p as u32;
                            sg += *p.add(1) as u32;
                            sr += *p.add(2) as u32;
                        }
                        n += 1;
                    }
                }
                if n > 0 {
                    let (r, g, b) = ((sr / n) as u8, (sg / n) as u8, (sb / n) as u8);
                    for yy in y0..(y0 + bs).min(y + h) {
                        for xx in x0..(x0 + bs).min(x + w) {
                            if xx < 0 || yy < 0 || xx >= self.w || yy >= self.h {
                                continue;
                            }
                            let o = ((yy as usize) * (self.w as usize) + xx as usize) * 4;
                            unsafe {
                                let p = self.bits.add(o);
                                *p = b;
                                *p.add(1) = g;
                                *p.add(2) = r;
                            }
                        }
                    }
                }
                bx += bs;
            }
            by += bs;
        }
    }

    /// 画笔半径。跟着第二行的粗细档走 —— 否则画笔永远同一个粗细，
    /// 用户改粗细却看不出变化，会以为控件坏了。
    fn brush_r(&self) -> i32 {
        brush_w(self.width)
    }

    /// 落一枚图章（勾 / 叉 / 贴纸）。颜色**在这里就固化进 op**（见 `stamp_color`）。
    ///
    /// 抽成方法而不是内联在 `on_mouse` 里：`on_mouse` 读的是 `CTX` 全局，
    /// 单测造不出来；这一层可以直接拿 `&mut Ctx` 断言"落进去的颜色是什么"，
    /// 于是"勾章必须是绿的"和"颜色得在 op 里"两条都有回归网。
    fn push_stamp(&mut self, x: i32, y: i32) {
        let kind = match self.tool {
            Tool::Check => Stamp::Check,
            Tool::Cross => Stamp::Cross,
            _ => Stamp::Smiley,
        };
        self.ops.push(Op::Stamp(x, y, stamp_color(kind, self.color), kind));
        self.redo.clear();
    }

    /* ---------- 线宽（W）与"生效笔宽"的换算 ----------

       **AM-0007 修 2 之后的订正**（owner：「荧光笔没法用滚轮控制粗细」）。

       `width` 是滚轮 / `[` `]` 唯一的那个 1..24 档位，但荧光笔的真实笔画是
       `marker_w(width)`，比档位粗 —— 老写法是 `width + 8`（9..32），
       于是三件事叠在一起，owner 的手感就是"滚了没反应"：
       ① 一档只加 1px，落在 9..32 上只有 3% 变化，半透明（现在是 `MARKER_ALPHA`）的粗线肉眼分不出；
       ② 二级条「笔尖」预览是 `(eff*2).clamp(4,18)`，`eff >= 9` 就已经顶到 18 ——
          **整条区间里预览圆点一动不动**，用户唯一的"尺子"失效；
       ③ 下限 9px 意味着"永远画不出细的"，怎么滚都还是粗的。

       现在的口径：**生效宽度 = 档位 × 2 + 6**（8..54，一档 2px，看得出来），
       预览圆点按**该工具自己的区间**归一化到 4..18（每个档位都会动），
       胶囊文案报的是**生效宽度**（滚一下数字走 2，不再是 1）。 */

    /// 荧光笔的生效笔画宽度（px）。档位 1..24 → 8..54。
    fn marker_w(&self) -> i32 {
        marker_w(self.width)
    }

    /// 滚轮反馈 / 胶囊里该报的粗细：报**真实生效宽度**，不是内部档位。
    ///
    /// 荧光笔报 12 而不是 3，用户看到的数字才和画面上那条线的粗细同量级。
    fn eff_width(&self) -> i32 {
        match self.tool {
            Tool::Marker => self.marker_w(),
            _ => self.width,
        }
    }

    /// 二级条「笔尖」预览里那个圆点的直径（px，4..18）。
    ///
    /// 按**当前工具自己的有效笔宽区间**归一化 —— 老公式 `(eff*2).clamp(4,18)`
    /// 在荧光笔/马赛克/橡皮擦上从第一档就饱和，滚轮滚到底圆点也不变。
    fn tip_diameter(&self) -> i32 {
        match self.tool {
            Tool::Marker => tip_dot(self.marker_w(), marker_w(W_MIN), marker_w(W_MAX)),
            Tool::Mosaic | Tool::Blur => tip_dot(self.brush_r(), brush_w(W_MIN), brush_w(W_MAX)),
            /* 橡皮擦的「大小」是独立字段，档位是 5 / 11 / 17 / 23（见 `on_mouse`） */
            Tool::Eraser => tip_dot(self.eraser_r, ERASER_R_MIN, ERASER_R_MAX),
            _ => tip_dot(self.width, W_MIN, W_MAX),
        }
    }

    /// 当前工具**会不会真的用上 `width`**（AM-0006：滚轮反馈文案要自解释）。
    ///
    /// 判据就是 `make_op` 里读 `self.width` 的那几条分支：矩形 / 椭圆 / 直线 /
    /// 箭头 / 铅笔 / 荧光笔。橡皮擦走 `eraser_r`、马赛克与模糊这一版只有矩形形态
    /// （`brush` 恒为 false）不吃线宽、文字走字号、图章/序号不吃线宽 ——
    /// 这些工具上用户滚完只会看到提示、画面上什么都没变，文案必须说清"切画笔生效"。
    ///
    /// 放在这里而不是 `wheel_at` 里内联一个 `matches!`：它描述的是**工具语义**，
    /// 以后 `make_op` 再加一个吃线宽的工具，这一处跟着改就够。
    fn uses_width(&self) -> bool {
        matches!(
            self.tool,
            Tool::Rect | Tool::Ellipse | Tool::Line | Tool::Arrow | Tool::Pen | Tool::Marker
        )
    }

    /// 把"起点 + 当前点 + 路径"变成一条标注。
    /// 拖动过程（预览）和松手（落库）都走它 —— 以前两边各写一份 match，
    /// 加一种工具就要改两处，漏一处就"预览有、松手没了"。
    fn make_op(&self, a: (i32, i32), b: (i32, i32), pts: &[(i32, i32)]) -> Option<Op> {
        let r = norm4(a, b);
        match self.tool {
            /* 橡皮擦：把拖过的笔迹变成一个 Erase op（半径跟二级条的"大小"格） */
            Tool::Eraser => {
                let mut p = pts.to_vec();
                if p.is_empty() {
                    p.push(a);
                }
                p.push(b);
                Some(Op::Erase(p, self.eraser_r))
            }
            Tool::Rect => Some(Op::Rect(r, self.color, self.width, self.fill)),
            Tool::Ellipse => Some(Op::Ellipse(r, self.color, self.width, self.fill)),
            Tool::Line => Some(Op::Line(a, b, self.color, self.width)),
            /* 头 / 尾样式在这里**固化进 op**（owner ③）：
               撤销 / 重做搬的是 op，不是当前工具状态 —— 只读 `self.arrow_*` 的话，
               点完二级条再撤销，早先画的那条箭头会跟着一起变头变尾。 */
            Tool::Arrow => Some(Op::Arrow(
                a,
                b,
                self.color,
                self.width,
                self.arrow_head,
                self.arrow_tail,
            )),
            Tool::Pen => Some(Op::Pen(pts.to_vec(), self.color, self.width)),
            /* 荧光笔：生效笔宽走 `marker_w`（档位 ×2+6），详见那张换算表 */
            Tool::Marker => Some(Op::Marker(pts.to_vec(), self.color, self.marker_w())),
            Tool::Mosaic => {
                if self.brush {
                    /* 画笔式：路径经过的地方都变成马赛克。形态在第二行选项行切，
                       再点一次工具按钮也能切（老手势保留）。 */
                    let mut p = pts.to_vec();
                    p.push(b);
                    Some(Op::MosaicPath(p, self.brush_r()))
                } else if r[2] > 2 || r[3] > 2 {
                    Some(Op::Mosaic(r))
                } else {
                    None
                }
            }
            Tool::Blur => {
                if self.brush {
                    /* 画笔式模糊（owner 2026-11-19 要的："高斯模糊也是如此"） */
                    let mut p = pts.to_vec();
                    p.push(b);
                    Some(Op::BlurPath(p, self.brush_r()))
                } else if r[2] > 3 && r[3] > 3 {
                    Some(Op::Blur(r))
                } else {
                    None
                }
            }
            /* 色块遮挡：拖出矩形，整块实心盖上去 */
            Tool::Block => {
                if r[2] > 2 && r[3] > 2 {
                    Some(Op::Block(r, self.color))
                } else {
                    None
                }
            }
            /* 引线气泡：拖出的矩形就是泡泡本体（最小 60×40 才像个泡泡） */
            Tool::Callout => {
                if r[2] > 12 && r[3] > 10 {
                    Some(Op::Callout(
                        [r[0], r[1], r[2].max(96), r[3].max(52)],
                        self.color,
                        String::new(),
                    ))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// 光标下最上层的图片 op（逆序 = 后插入的在上，与 `draw_ops` 顺序一致）。
    fn image_at(&self, x: i32, y: i32) -> Option<usize> {
        self.ops.iter().enumerate().rev().find_map(|(i, op)| match op {
            Op::Image(im) if im.contains(x, y) => Some(i),
            _ => None,
        })
    }

    /// 选中的图片画一圈强调色外框：不然用户不知道 Delete 会删谁。
    fn draw_img_sel(&mut self) {
        let Some(i) = self.sel_op else { return };
        let Some(Op::Image(im)) = self.ops.get(i) else { return };
        let (x, y, w, h) = (im.x, im.y, im.w, im.h);
        let c = self.pal.accent;
        self.pframe(x - 1, y - 1, x + w + 1, y + h + 1, 1, c);
    }

    /// 弹一句一次性提示（插入失败等）。到点由 `tick` 清掉。
    fn show_notice(&mut self, msg: String) {
        self.notice = Some((msg, std::time::Instant::now()));
        /* 长提示走"顶部居中横幅"，并且把上一次的浮动提示落点清掉 ——
           不清的话这句会挂在 900ms 前那个光标位置上，看着像残留。 */
        self.notice_at = None;
        self.notice_ttl = NOTICE_MS;
        unsafe {
            SetTimer(self.hwnd, 1, 20, 0);
        }
        self.render();
    }

    /// 光标旁边的一次性小提示（AM-0006：滚轮调线宽的反馈）。
    ///
    /// 为什么不复用 `show_notice` 的顶部横幅：那个在 y=18，用户滚轮时眼睛在**选区内**，
    /// 顶部横幅根本不在视野里 —— 反馈要出现在"正在操作的地方"才算反馈。
    /// **这里不 `render`**：调用方（`wheel_at`）紧接着还要画一帧，连画两次白扔 8ms。
    fn show_notice_near(&mut self, msg: String, x: i32, y: i32, ttl_ms: u64) {
        self.notice = Some((msg, std::time::Instant::now()));
        self.notice_at = Some((x, y));
        self.notice_ttl = ttl_ms;
        unsafe {
            SetTimer(self.hwnd, 1, 20, 0);
        }
    }

    /// 胶囊必须**避开**的矩形（AM-0007 修 1 ②）：主条 / 二级条 / 菜单 / 下拉 / 二级面板。
    ///
    /// 只收"这一帧真的画在屏幕上"的那几块（宽度 > 0），否则空矩形会把候选位置
    /// 白白挤掉 —— 例如没有选区时主条是 `[0;4]`，它会和整屏左上角永远"相交"。
    fn notice_avoid(&self) -> Vec<[i32; 4]> {
        let mut v: Vec<[i32; 4]> = Vec::new();
        if self.has_sel() && self.bar[2] > 0 && self.bar[3] > 0 {
            v.push(self.bar);
        }
        if self.subbar[2] > 0 && self.subbar[3] > 0 {
            v.push(self.subbar);
        }
        if self.menu_open && self.menu[2] > 0 && self.menu[3] > 0 {
            v.push(self.menu);
        }
        if self.drop.is_some() && self.drop_rect[2] > 0 && self.drop_rect[3] > 0 {
            v.push(self.drop_rect);
        }
        if self.sub_open.is_some() && self.sub[2] > 0 && self.sub[3] > 0 {
            v.push(self.sub);
        }
        /* 「更多」面板：胶囊不许压住它（与主条/二级条同一原则，AM-0007 修 1 ②） */
        if self.more_open && self.more[2] > 0 && self.more[3] > 0 {
            v.push(self.more);
        }
        v
    }

    /// 一次性提示条。中文只能走 `DrawTextW`。
    ///
    /// 同一个 `notice` 有两种摆法（AM-0006）：
    /// · `notice_at = None` → **顶部居中横幅**，15px / 40 高（插入失败之类要读完的话）；
    /// · `notice_at = Some(p)` → **光标旁的小胶囊**，13px / 28 高（滚轮调线宽），
    ///   落点交给 `bubble_layout`：永远不出屏、不盖住光标、**也不再压住主条/二级条/浮层**
    ///   （AM-0007 修 1 ② —— 以前它正好糊在二级条上）。
    fn draw_notice(&mut self) {
        let Some((msg, _)) = self.notice.clone() else {
            return;
        };
        let (fpx, th, pad) = match self.notice_at {
            Some(_) => (13, 28, 10),
            None => (15, 40, 12),
        };
        let tw = ((msg.chars().count() as i32) * fpx + pad * 2 + 16).min((self.w - 40).max(120));
        let (x, y) = match self.notice_at {
            None => (((self.w - tw) / 2).max(8), 18),
            Some((mx, my)) => {
                let r = bubble_layout(mx, my, tw, th, self.w, self.h, &self.notice_avoid());
                (r[0], r[1])
            }
        };
        let rad = if th >= 40 { 12 } else { 8 };
        /* AM-0004（P5）：底与字改走 `pal` —— 以前是**硬编码** `0x1C1C1A` α0.90 + 白字，
           浅色主题下就是"黑块白字压在浅色文档上"。现在浅色是白卡深字，自动跟着主题。
           α0.90 去掉不影响任何 alpha 语义：它本来只是"混 10% 底图"（`put()` 不写 alpha）。 */
        self.pfill_round(x - 1, y - 1, x + tw + 1, y + th + 1, rad + 1, self.pal.edge);
        self.pfill_round(x, y, x + tw, y + th, rad, self.pal.bg);
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        let wide: Vec<u16> = msg.encode_utf16().collect();
        unsafe {
            let f = CreateFontW(-fpx, 0, 0, 0, 400, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let old = SelectObject(self.mem, f);
            SetBkMode(self.mem, TRANSPARENT);
            SetTextColor(self.mem, rgb(self.pal.icon));
            let mut rc = RectPos {
                left: x + pad,
                top: y,
                right: x + tw - pad,
                bottom: y + th,
            };
            DrawTextW(
                self.mem,
                wide.as_ptr(),
                wide.len() as i32,
                &mut rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(self.mem, old);
            DeleteObject(f);
        }
        /* ClearType 会把字形像素的 alpha 写成 0（见 `force_alpha` 的注释），
           这块是实心提示条，整块拉满 alpha 最省事。
           AM-0004：加了 1px 描边，**solidify 必须扩到含描边那一圈** ——
           少这一圈的后果是真机上看得出"文字那一行的左右各一条透底细线"，
           而离屏 BMP 忽略 alpha，预览永远看不出来。 */
        self.solidify([x - 1, y - 1, tw + 2, th + 2]);
    }

    /// 工具栏位置与尺寸（宽度由 `bar_w` 累加，尺寸见 `BTN_W` 那一段注释）。
    fn bar_layout(&mut self) {
        /* 实拍：**没有左右内距**（第一个格子的左边界就是内容左边界） */
        let mut bw = 0;
        let mut prev: Option<BarKind> = None;
        for k in self.bar_cells().iter().copied() {
            if let Some(p) = prev {
                bw += bar_gap(p, k);
            }
            bw += bar_w(k);
            prev = Some(k);
        }
        let bh = BAR_H;
        let (x, y) = match self.sel {
            Some([sx, sy, sw, sh]) if sw > 8 && sh > 8 => {
                /* 下方 **8px**（AM-0004：14 → 8，PRD §2 S1 的"归属感"）。
                   **两处必须一起改** —— 只改一处就会出现"翻到上方时距离还是 14"的不对称。
                   放不下翻到上方，再不够就贴着顶边。 */
                let y = if sy + sh + 8 + bh + 6 < self.h {
                    sy + sh + 8
                } else {
                    (sy - bh - 8).max(4)
                };
                /* **居中于选区**，不再左对齐（左对齐时选区一窄，工具条就甩到右边） */
                (sx + sw / 2 - bw / 2, y)
            }
            _ => ((self.w - bw) / 2, self.h - bh - 56),
        };
        self.bar = [x.max(4).min((self.w - bw - 4).max(4)), y, bw, bh];
    }

    /// **当前该显示哪一条主条**。长截图模式下换成 `LONG_BAR`（只剩 5 格），
    /// 其余情况就是常态的 16 格。
    ///
    /// 布局（`bar_layout`）、命中（`bar_hit`）、绘制（`draw_bar`）**全部只认这两个
    /// 方法**，所以换条子只有这一处开关 —— 三处各写一遍 `if long_on` 迟早会漏一处，
    /// 症状是"画出来 5 格、点到第 7 格"这种对不上号的错位。
    fn bar_cells(&self) -> &'static [BarKind] {
        if self.long_on {
            &LONG_BAR
        } else {
            &BAR
        }
    }

    fn bar_len(&self) -> usize {
        self.bar_cells().len()
    }

    fn bar_item(&self, i: usize) -> BarKind {
        self.bar_cells()[i]
    }

    /// 第 i 项的左上角 x（顺序累加，画与点共用同一份）
    fn bar_item_x(&self, i: usize) -> i32 {
        let mut x = self.bar[0];
        for j in 0..i {
            if j > 0 {
                x += bar_gap(self.bar_item(j - 1), self.bar_item(j));
            }
            x += bar_w(self.bar_item(j));
        }
        x
    }

    /// 命中：返回按钮下标；点在分隔条上也返回它的下标（调用方忽略 Sep）。
    /// 没选区时工具栏不画，也不该命中 —— 否则会点到屏幕上根本看不见的按钮。
    fn bar_hit(&self, x: i32, y: i32) -> Option<usize> {
        if !self.has_sel() {
            return None;
        }
        let [_, by, _, bh] = self.bar;
        if y < by || y >= by + bh {
            return None;
        }
        for i in 0..self.bar_len() {
            let ix = self.bar_item_x(i);
            let w = bar_w(self.bar_item(i));
            if x >= ix && x < ix + w {
                return Some(i);
            }
        }
        None
    }

    /// 某一格在当前状态下是不是"选中"。
    ///
    /// 为什么需要它而不是 `t == self.tool`：主条第一格是**形状格**（画的、点的都是
    /// `self.shape`），马赛克格同时代表马赛克与高斯模糊 —— 这两个格子的"选中"
    /// 是"状态属于这一族"，不是"完全相等"。
    fn cell_active(&self, k: BarKind) -> bool {
        match k {
            BarKind::Tool(Tool::Rect) => matches!(self.tool, Tool::Rect | Tool::Ellipse),
            BarKind::Tool(Tool::Mosaic) => matches!(self.tool, Tool::Mosaic | Tool::Blur),
            BarKind::Tool(t) => self.tool == t,
            _ => false,
        }
    }

    /// 这一格该画哪个工具的图标（形状格画当前形状、马赛克格画当前形态）
    fn cell_tool(&self, k: BarKind) -> Option<Tool> {
        match k {
            BarKind::Tool(Tool::Rect) => Some(self.shape),
            BarKind::Tool(Tool::Mosaic) => Some(if self.mosaic_blur {
                Tool::Blur
            } else {
                Tool::Mosaic
            }),
            BarKind::Tool(t) => Some(t),
            _ => None,
        }
    }

    /// 复制格右段的宽度（点它 = 展开输出菜单）。
    const COPY_MORE_W: i32 = 14;

    /// 这个点是不是落在复制格的"右段"（展开菜单的那一小块）
    fn copy_more_hit(&self, x: i32, y: i32) -> bool {
        let Some(i) = self.bar_hit(x, y) else {
            return false;
        };
        if !matches!(self.bar_item(i), BarKind::Act("copy")) {
            return false;
        }
        let ix = self.bar_item_x(i);
        x >= ix + BTN_W - Self::COPY_MORE_W
    }

    /// 切到某个工具（**只改状态，不重绘**，重绘由调用方负责）
    fn set_tool(&mut self, t: Tool) {
        /* 切工具就收面板（QA 复判 hold ②）：鼠标那条路是在 `on_mouse` 的 ⓪ 段
           "点面板外 = 收起"里收的，键盘这条路（字母键 → `pick_tool`）根本不经过那里，
           不在这里收就变成"鼠标切工具收、键盘切工具不收"两种行为 ——
           而 `color_panel_layout` 只会在**新工具没有色块**时才被动收起，
           铅笔→矩形这种"两个都有色块"的切换会让面板换个锚点继续开着。
           统一成"切工具 = 收起"最省心：用户刚换了工具，注意力已经不在色上了。 */
        self.close_color_panel();
        self.tool = match t {
            /* 形状格 / 马赛克格的"点它用当前形态" */
            Tool::Rect | Tool::Ellipse => self.shape,
            Tool::Mosaic | Tool::Blur => {
                /* 实拍的马赛克二级条第一格是"笔尖" —— 说明它是**涂抹**式的，
                   所以进入这个工具时默认走笔刷；想拖矩形就点一下那一格（见 `SubKind::Tip`）。 */
                self.brush = true;
                if self.mosaic_blur {
                    Tool::Blur
                } else {
                    Tool::Mosaic
                }
            }
            _ => t,
        };
        /* 荧光笔的默认墨色（AM-0008）：现实里的荧光笔是**黄的**。默认的标注红压成
           半透明粗线之后既不像荧光笔、也不像红笔，是一团发脏的粉。

           为什么不在 `Ctx::new` 里改默认色：`color` 是**所有**工具共用的一个字段，
           改初值等于把箭头 / 形状 / 文字 / 序号的默认色一起换掉（那些是红的）。

           为什么只在"当前色还是全局默认红"时才切：这个判据的含义是"用户还没自己挑过色"。
           用户一旦从色板上选过（哪怕是别的红），就一律照他选的来 —— 抢用户手里的色
           比"默认不是黄的"更意外。切过去之后也**不**切回来：留着黄去画箭头是用户
           自己的选择，悄悄改回去才是惊喜。 */
        if self.tool == Tool::Marker && self.color == DEFAULT_INK {
            self.color = MARKER_INK;
        }
    }

    /// 选工具（键盘用）。会自己重绘 —— 键盘那些 match 分支都是"改完就地重画"。
    fn pick_tool(&mut self, t: Tool) {
        self.set_tool(t);
        self.render();
        /* 这颗工具最容易"点了以为没反应"：选完工具还要在画面上点一下才弹选图框。
           明说一次，省得 owner 对着工具栏图标反复点（0.6.4 报的就是这个）。 */
        if t == Tool::Image {
            self.show_notice("在选区内点一下，选择要插入的图片".into());
        }
    }

    /// 点主条上的工具格。
    ///
    /// **再点一次已经选中的工具 = 回到 `Select`**：主条上没有"选择"格（Snipaste 也没有），
    /// 回到"没有工具"（新建/移动/缩放选区）只能靠这一下 ——
    /// 否则用户点了铅笔之后就再也挪不动选区了。这是本版对旧手势的**唯一**语义变更。
    fn bar_tool_click(&mut self, t: Tool) {
        if self.cell_active(BarKind::Tool(t)) {
            /* 这条分支不走 `set_tool`，所以"切工具就收面板"这一条得自己补一次 ——
               否则"再点一次已选中的工具 = 回 Select"会把面板留在原地。 */
            self.close_color_panel();
            self.tool = Tool::Select;
        } else {
            self.set_tool(t);
        }
    }

    /* ---------- 二级选项条（Snipaste 的"第二行"） ----------

       纪律与主条一样：`subbar_layout` 算一次矩形；**格子的排布只由
       `subbar_items()` 一处给出**，绘制（`draw_subbar`）与命中（`subbar_hit`）
       都读它 —— 想加一格只改 `kinds_of()`，不可能出现"画了但点不到"。 */

    /// 当前工具对应的二级条格序列。空 = 这个工具没有二级条（如 `Select`）。
    fn kinds_of(&self, t: Tool) -> Vec<SubKind> {
        match t {
            /* 形状：填充开关 ｜ 矩形 / 椭圆 ｜ 颜色 */
            Tool::Rect | Tool::Ellipse => {
                let mut v = vec![
                    SubKind::Tip,
                    SubKind::Fill,
                    SubKind::Sep,
                    SubKind::Shape(Tool::Rect),
                    SubKind::Shape(Tool::Ellipse),
                    SubKind::Sep,
                ];
                v.extend(Self::color_tail());
                v
            }
            /* 箭头：**头 / 尾两个循环按钮**（owner ③）｜ 颜色。
               0.6.11 这两格是"两种箭头样式"（其实画得一模一样），现在各自控制一端。 */
            Tool::Arrow => {
                let mut v = vec![
                    SubKind::Tip,
                    SubKind::Sep,
                    SubKind::ArrowStyle(0),
                    SubKind::ArrowStyle(1),
                    SubKind::Sep,
                ];
                v.extend(Self::color_tail());
                v
            }
            /* 铅笔：只有颜色（实拍如此，没有别的控件） */
            Tool::Pen => {
                let mut v = vec![SubKind::Tip, SubKind::Sep];
                v.extend(Self::color_tail());
                v
            }
            /* 荧光笔：笔尖 ｜ 填充 ｜ 颜色 */
            Tool::Marker => {
                let mut v = vec![SubKind::Tip, SubKind::Fill, SubKind::Sep];
                v.extend(Self::color_tail());
                v
            }
            /* 马赛克 / 高斯模糊：笔尖 ｜ 填充 ｜ 马赛克格 ｜ 滑块 ｜ 数值（**没有色板**） */
            Tool::Mosaic | Tool::Blur => vec![
                SubKind::Tip,
                SubKind::Fill,
                SubKind::Sep,
                SubKind::MosaicCell,
                SubKind::Slider,
                SubKind::Value,
            ],
            /* 文字：B I A ｜ 字体下拉 ｜ 字号 ｜ 颜色 */
            Tool::Text => {
                let mut v = vec![
                    SubKind::Bold,
                    SubKind::Italic,
                    SubKind::SizeA,
                    SubKind::Sep,
                    SubKind::Font,
                    SubKind::FontSize,
                ];
                v.extend(Self::color_tail());
                v
            }
            /* 橡皮擦：笔尖 ｜ 大小（实拍就这两格） */
            Tool::Eraser => vec![SubKind::Tip, SubKind::Fill],
            _ => Vec::new(),
        }
    }

    /// 「当前色 + 2×10 色板」这一串尾巴（每种用得到颜色的工具都一样）
    fn color_tail() -> Vec<SubKind> {
        vec![SubKind::Swatch, SubKind::Palette]
    }

    /// 一格的宽度（实拍量出来的）
    fn sub_item_w(&self, k: SubKind) -> i32 {
        match k {
            /* 笔尖格：与主条同宽，蓝底 + 白圆点 */
            SubKind::Tip => BTN_W,
            SubKind::Sep => SEP_W,
            SubKind::Fill => BTN_W,
            SubKind::Shape(_) => BTN_W,
            /* 箭头样式：第一个是下拉框（54），第二个是普通格（40） */
            SubKind::ArrowStyle(0) => 54,
            SubKind::ArrowStyle(_) => BTN_W,
            SubKind::MosaicCell => 32,
            /* 实拍：马赛克那条总宽 246 = 40+40+5+4+32+10+83+10+22。
               滑块轨道给 83（原来 56，整条窄了 31px）。 */
            SubKind::Slider => 83,
            SubKind::Value => 22,
            SubKind::Bold | SubKind::Italic | SubKind::SizeA => BTN_W,
            /* 字体下拉框：实拍 173×30（"Microsoft YaHei UI" + ▾） */
            SubKind::Font => 173,
            /* 字号框：实拍 71 宽 */
            SubKind::FontSize => 71,
            /* 当前色大色块：实拍 30×30 */
            SubKind::Swatch => 30,
            /* 2 行 × 10 列色板：158×30 */
            SubKind::Palette => PAL_W,
        }
    }

    /// 相邻两格之间的间距（实拍：格子挨格子为 0；分隔线两侧 4）
    fn sub_gap(&self, prev: SubKind, cur: SubKind) -> i32 {
        if matches!(cur, SubKind::Sep) {
            return 0;
        }
        if matches!(prev, SubKind::Sep) {
            return 4;
        }
        /* 色块两侧要留一点呼吸（实拍 3~4px） */
        if matches!(prev, SubKind::Swatch) || matches!(cur, SubKind::Swatch) {
            return 4;
        }
        /* 马赛克那条：格子之间留 10（实拍 1105→1113→1155→1233 的间距取整） */
        if matches!(prev, SubKind::MosaicCell) || matches!(cur, SubKind::MosaicCell) {
            return 10;
        }
        if matches!(prev, SubKind::Slider) || matches!(cur, SubKind::Slider) {
            return 10;
        }
        /* 文字的字体框与字号框之间实拍是 8 */
        if matches!(prev, SubKind::Font) || matches!(cur, SubKind::FontSize) {
            return 8;
        }
        if matches!(prev, SubKind::Fill) {
            /* 荧光笔 / 马赛克的"板擦格"后面接分隔线时不留缝（由上面 Sep 分支管）；接其它格留 4 */
            return 4;
        }
        0
    }

    /// 二级条的格子排布（**相对二级条内容左上角**，高度 = `SUB_H`）
    ///
    /// 返回 `(格子列表, 总宽)`。绘制与命中都调它 —— 这是"同源"的落点。
    fn subbar_items(&self) -> (Vec<(SubKind, [i32; 4])>, i32) {
        let kinds = self.kinds_of(self.tool);
        let mut out: Vec<(SubKind, [i32; 4])> = Vec::with_capacity(kinds.len());
        let mut x = 0i32;
        let mut prev: Option<SubKind> = None;
        for k in kinds {
            if let Some(p) = prev {
                x += self.sub_gap(p, k);
            }
            let w = self.sub_item_w(k);
            out.push((k, [x, 0, w, SUB_H]));
            x += w;
            prev = Some(k);
        }
        (out, x)
    }

    /// 二级条的矩形：主条**左对齐正下方** 4px；下方放不下就翻到主条上方。
    /// 宽度随内容；右边界超屏时整体左移（夹到屏幕内）。
    fn subbar_layout(&mut self) {
        self.subbar = [0; 4];
        if !self.has_sel() {
            return;
        }
        let (items, w) = self.subbar_items();
        if items.is_empty() || w <= 0 {
            return;
        }
        let h = SUB_H;
        let x = self.bar[0].max(4).min((self.w - w - 4).max(4));
        let by = self.bar[1] + self.bar[3] + SUB_DY;
        let y = if by + h + 4 <= self.h {
            by
        } else {
            (self.bar[1] - SUB_DY - h).max(4)
        };
        self.subbar = [x, y, w, h];
    }

    /// 二级条命中：返回那一格的种类（`Sep` 也返回，调用方忽略）。
    /// 与 `subbar_items()` 同源，所以"画了但点不到"在结构上不可能发生。
    fn subbar_hit(&self, x: i32, y: i32) -> Option<SubKind> {
        if !self.has_sel() || self.subbar[2] <= 0 || !inside(self.subbar, x, y) {
            return None;
        }
        let lx = x - self.subbar[0];
        let ly = y - self.subbar[1];
        let (items, _) = self.subbar_items();
        for (k, r) in items {
            if lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3] {
                return Some(k);
            }
        }
        None
    }

    /// 色板整块那一格里，`(x,y)` 命中的颜色（落在 2px 缝里 = None）
    fn palette_at(&self, r: [i32; 4], x: i32, y: i32) -> Option<u32> {
        let lx = x - r[0];
        let ly = y - r[1];
        /* 色板垂直居中于 40 高的条（实拍：30 高，上下各 5） */
        let oy = (r[3] - PAL_H) / 2;
        let ly = ly - oy;
        if lx < 0 || ly < 0 {
            return None;
        }
        let col = lx / (PAL_CELL + PAL_GAP);
        let row = ly / (PAL_CELL + PAL_GAP);
        if col >= PAL_COLS || row >= 2 {
            return None;
        }
        if lx % (PAL_CELL + PAL_GAP) >= PAL_CELL || ly % (PAL_CELL + PAL_GAP) >= PAL_CELL {
            return None;
        }
        PALETTE.get((row * PAL_COLS + col) as usize).copied()
    }

    /// 强度滑块：`x` 落在轨道上 → 1..=10
    fn slider_value(&self, r: [i32; 4], x: i32) -> i32 {
        let t = ((x - r[0]).clamp(0, r[2].max(1)) as f32) / (r[2].max(1) as f32);
        (1.0 + t * 9.0).round() as i32
    }

    /// 二级条里某一类格子的矩形（滚轮判断"光标停在哪个控件上"要用）
    fn sub_rect(&self, want: SubKind) -> Option<[i32; 4]> {
        let (items, _) = self.subbar_items();
        items
            .into_iter()
            .find(|(k, _)| *k == want)
            .map(|(_, r)| [self.subbar[0] + r[0], self.subbar[1] + r[1], r[2], r[3]])
    }

    /* ---------- 下拉浮层（字体 / 字号） ---------- */

    /// 一个下拉里的候选项（**唯一定义处**：`drop_layout`/`drop_hit`/`draw_drop` 都读它）
    fn drop_items(&self, k: DropKind) -> Vec<String> {
        match k {
            DropKind::Font => FONTS.iter().map(|f| f.to_string()).collect(),
            DropKind::Size => TEXT_SIZES.iter().map(|v| v.to_string()).collect(),
        }
    }

    /// 当前值在下拉里的下标（用来高亮"现在是哪一项"）
    fn drop_current(&self, k: DropKind) -> usize {
        match k {
            DropKind::Font => self.font.min(FONTS.len() - 1),
            DropKind::Size => self.text_sel.min(TEXT_SIZES.len() - 1),
        }
    }

    /// 下拉的矩形：贴**那一格**的下沿、左对齐；下方放不下就翻到格子上方；
    /// 右边界夹进屏幕。绘制（`draw_drop`）与命中（`drop_hit`）都读 `self.drop_rect`。
    fn drop_layout(&mut self) {
        self.drop_rect = [0; 4];
        let Some(k) = self.drop else {
            self.drop_hover = None;
            return;
        };
        /* 锚点 = 二级条里那一格（字体框 / 字号框 / A 钮）。找不到就不开。 */
        let anchor = match k {
            DropKind::Font => self.sub_rect(SubKind::Font),
            DropKind::Size => self
                .sub_rect(SubKind::FontSize)
                .or_else(|| self.sub_rect(SubKind::SizeA)),
        };
        let Some(a) = anchor else {
            self.drop = None;
            return;
        };
        let n = self.drop_items(k).len();
        let h = drop_h(n);
        let w = DROP_W.min((self.w - 8).max(60));
        let x = a[0].max(4).min((self.w - w - 4).max(4));
        let by = a[1] + a[3] + 2;
        let y = if by + h + 4 <= self.h {
            by
        } else {
            (a[1] - 2 - h).max(4)
        };
        self.drop_rect = [x, y, w, h];
    }

    /// 下拉命中：返回候选项下标（落在内距/缝上 = None）
    fn drop_hit(&self, x: i32, y: i32) -> Option<usize> {
        let k = self.drop?;
        if self.drop_rect[2] <= 0 || !inside(self.drop_rect, x, y) {
            return None;
        }
        let rel = y - self.drop_rect[1] - DROP_PAD;
        if rel < 0 {
            return None;
        }
        let i = (rel / DROP_ITEM_H) as usize;
        if i >= self.drop_items(k).len() {
            return None;
        }
        Some(i)
    }

    /// 选中下拉里的第 i 项并收起
    fn drop_apply(&mut self, i: usize) {
        let Some(k) = self.drop else { return };
        match k {
            DropKind::Font => {
                if i < FONTS.len() {
                    self.font = i;
                }
            }
            DropKind::Size => {
                if i < TEXT_SIZES.len() {
                    self.text_sel = i;
                }
            }
        }
        self.drop = None;
        self.drop_hover = None;
    }

    /// 画下拉：卡片底 + 每项一行（当前值高亮 + 左侧小圆点）
    fn draw_drop(&mut self) {
        let Some(k) = self.drop else { return };
        if self.drop_rect[2] <= 0 {
            return;
        }
        let [x, y, w, h] = self.drop_rect;
        self.bar_plate(x, y, w, h, 8);
        let items = self.drop_items(k);
        let cur = self.drop_current(k);
        let face: Vec<u16> = "Microsoft YaHei ".encode_utf16().collect();
        let pal = self.pal;
        for (i, label) in items.iter().enumerate() {
            let iy = y + DROP_PAD + i as i32 * DROP_ITEM_H;
            if Some(i) == self.drop_hover {
                self.pfill_round(x + 4, iy, x + w - 4, iy + DROP_ITEM_H, 6, pal.hover);
            }
            if i == cur {
                /* 当前值：左侧 3px 圆点 + 强调色字（和主菜单的"当前项"同一套语汇） */
                self.pdisc_aa((x + 12) as f32, (iy + DROP_ITEM_H / 2) as f32, 3.0, pal.active);
            }
            unsafe {
                let f = CreateFontW(-13, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
                let oldf = SelectObject(self.mem, f);
                SetBkMode(self.mem, TRANSPARENT);
                SetTextColor(
                    self.mem,
                    rgb(if i == cur { pal.accent } else { pal.icon }),
                );
                let u: Vec<u16> = label.encode_utf16().collect();
                let mut rc = RectPos {
                    left: x + 22,
                    top: iy,
                    right: x + w - 10,
                    bottom: iy + DROP_ITEM_H,
                };
                /* 0x20 = DT_SINGLELINE，0x4 = DT_VCENTER */
                DrawTextW(self.mem, u.as_ptr(), u.len() as i32, &mut rc, 0x20 | 0x4);
                SelectObject(self.mem, oldf);
                DeleteObject(f);
            }
        }
        self.solidify([x, y, w, h]);
    }

    /* ---------- 内嵌色板 + 取色器（AM-C1） ---------- */

    /// 面板里各块的**绝对**矩形（面板没开时是一堆零宽矩形 —— 调用方一律先判
    /// `color_panel[2] > 0`，与 `menu` / `sub` / `more` 同一套判据惯例）
    fn color_geom(&self) -> ColorGeom {
        ColorGeom::rel().at(self.color_panel)
    }

    /// 这一刻该显示的 HSV（面板开着时以 `color_hsv` 为真源，理由见那个字段的注释）
    fn hsv_now(&self) -> (f32, f32, f32) {
        self.color_hsv.unwrap_or_else(|| rgb_to_hsv(self.color))
    }

    /// 开面板：从当前色反算一次当起点，然后立刻算几何（这一帧就要画）
    fn open_color_panel(&mut self) {
        self.color_open = true;
        self.color_drag = None;
        self.color_hsv = Some(rgb_to_hsv(self.color));
        self.color_panel_layout();
    }

    /// 收面板：**连几何一起清零**。
    /// `over_ui` / `color_part_at` / `draw_color_panel` 全都以 `color_panel[2] > 0`
    /// 当"面板存在"的判据，留着旧矩形会让鼠标在虚空里被吃掉（鼠标扫过原位置时
    /// 放大镜不出现、滚轮不改线宽，而画面上什么都没有）。
    fn close_color_panel(&mut self) {
        self.color_open = false;
        self.color_panel = [0; 4];
        self.color_drag = None;
        self.color_hsv = None;
    }

    /// Esc 的**第一档**：内嵌取色面板开着 → 只收面板，会话继续。
    ///
    /// 层级顺序是 owner 定的手感，硬要求：
    /// 取色面板 → 输入框 → 长截图 → 「更多」→ 下拉 → 二级面板 → 主菜单 → 退出会话。
    /// 面板排在最前，是因为它是"最近打开、画得最靠上"的那一层；排在输入框后面就会出现
    /// "面板还开着，输入框却先没了"。
    ///
    /// ⚠ **看不见的面板不许吃键**（QA 复判 hold ①）：`color_open` 与"有几何"是两个
    /// 状态，`color_panel_layout` 在 `!has_sel()` 时只清几何、**故意不关** `color_open`
    /// （那样选区重新变大时面板能自己回来）。于是存在一个"半开"中间态 ——
    /// 面板开着、用户把选区拖角缩到 7~8px（`Drag::Resize` 只要求 > 6，而 `has_sel`
    /// 要求 > 8）→ 主条与面板一起消失、`color_open` 还是 true。这时如果只看
    /// `color_open`，用户眼前空无一物、按 Esc 第一下却什么都不发生（被这一档白吃），
    /// 第二下才退会话 —— 手感上就是"Esc 坏了一次"。
    /// 所以判据是"**开着且看得见**"；几何为零时把状态清干净再交回后面的档位。
    fn esc_closes_color_panel(&mut self) -> bool {
        if !self.color_open {
            return false;
        }
        if self.color_panel[2] <= 0 {
            self.close_color_panel();
            return false;
        }
        self.close_color_panel();
        true
    }

    /// 面板的矩形：锚点 = 二级条里那颗「当前色」色块，**优先贴在它下面**，
    /// 下方放不下就翻到上面（与 `drop_layout` 同一套翻转逻辑），左右夹在屏内。
    fn color_panel_layout(&mut self) {
        if !self.color_open || !self.has_sel() {
            /* 只清几何、**不关** `color_open`：选区被临时缩到 8px 以下（拖角把手时
               每一帧都会）不该把面板"忘掉"，拉回来还要在。代价是会出现"开着但没有
               几何"的中间态，那个态由 `esc_closes_color_panel` 和 `color_part_at`
               / `color_preset_at` 的 `color_panel[2] <= 0` 判据一起兜住。 */
            self.color_panel = [0; 4];
            return;
        }
        let Some(a) = self.sub_rect(SubKind::Swatch) else {
            /* 当前工具没有色块（用户切到了橡皮擦之类）：面板无处可贴 —— 直接收，
               而不是让它停在上一帧的位置上（那会变成一块点不动的幽灵浮层）。 */
            self.close_color_panel();
            return;
        };
        let (w, h) = (CP_W, CP_H);
        let x = a[0].max(4).min((self.w - w - 4).max(4));
        let by = a[1] + a[3] + 4;
        let y = if by + h + 4 <= self.h {
            /* `.max(4)` 与翻上那支对称（纯防御）：只有"整块选区跑到画布上方之外"时
               `a[1]` 才会把面板推出屏，那时色块本身也在屏外、点不到，但让几何落在
               视野内总比留下一个负 y 的矩形好读（`over_ui` / 命中全靠它算）。 */
            by.max(4)
        } else {
            (a[1] - 4 - h).max(4)
        };
        self.color_panel = [x, y, w, h];
    }

    /// 落点 → 面板里的哪一维（SV 方块 / 色相条）。两处都能按、都能拖。
    fn color_part_at(&self, x: i32, y: i32) -> Option<ColorPart> {
        if self.color_panel[2] <= 0 {
            return None;
        }
        let g = self.color_geom();
        if inside(g.sv, x, y) {
            Some(ColorPart::Sv)
        } else if inside(g.hue, x, y) {
            Some(ColorPart::Hue)
        } else {
            None
        }
    }

    /// 落点 → 预设格的颜色（落在 2px 缝里 = None）
    fn color_preset_at(&self, x: i32, y: i32) -> Option<u32> {
        if self.color_panel[2] <= 0 {
            return None;
        }
        let r = self.color_geom().palette;
        if !inside(r, x, y) {
            return None;
        }
        let (lx, ly) = (x - r[0], y - r[1]);
        let step = PAL_CELL + PAL_GAP;
        if lx % step >= PAL_CELL || ly % step >= PAL_CELL {
            return None;
        }
        let (col, row) = (lx / step, ly / step);
        if col >= PAL_COLS || row >= 2 {
            return None;
        }
        PALETTE.get((row * PAL_COLS + col) as usize).copied()
    }

    /// 把落点换算成新颜色。按下与拖动**共用这一处** —— 所以"预览和落值"不可能分叉。
    fn color_apply_at(&mut self, part: ColorPart, x: i32, y: i32) {
        let g = self.color_geom();
        let (h, s, v) = self.hsv_now();
        let (nh, ns, nv) = match part {
            /* 拖 SV 方块 = "在当前色相这张平面上挪"，色相原样保留 */
            ColorPart::Sv => {
                let (ns, nv) = sv_at(g.sv, x, y);
                (h, ns, nv)
            }
            /* 拖色相条只改色相：s/v 保留，否则拖一下色相就跳回满饱和满明度 */
            ColorPart::Hue => (hue_at(g.hue, x), s, v),
        };
        self.color_hsv = Some((nh, ns, nv));
        self.color = hsv_to_rgb(nh, ns, nv);
    }

    /// 直接设成某个 RGB（点预设格）：同步反算，否则面板上的取色环与色相标记会停在旧位置
    fn color_set_rgb(&mut self, c: u32) {
        self.color = c;
        self.color_hsv = Some(rgb_to_hsv(c));
    }

    /// 画面板：卡片底 + SV 方块 + 色相条 + 当前色 / hex + 20 色预设格。
    fn draw_color_panel(&mut self) {
        if !self.color_open || self.color_panel[2] <= 0 {
            return;
        }
        let [bx, by, bw, bh] = self.color_panel;
        self.bar_plate(bx, by, bw, bh, 8);
        let g = self.color_geom();
        let pal = self.pal;
        let cur = self.color;
        let (hh, ss, vv) = self.hsv_now();

        /* ① SV 方块：按当前色相逐像素填。176×104 = 18304 次 `put`（纯内存写，0.3ms 量级）。
           不做"按色相缓存"：那要多养一份 18k 的缓冲，而它只在**拖色相**时才真的变，
           收益换不来一处可写错的同步点。 */
        let sw = g.sv[2].max(2);
        let sh = g.sv[3].max(2);
        for yy in 0..sh {
            let v = 1.0 - yy as f32 / (sh - 1) as f32;
            for xx in 0..sw {
                let s = xx as f32 / (sw - 1) as f32;
                let (r, gg, b) = hsv_rgb_f(hh, s, v);
                self.put(g.sv[0] + xx, g.sv[1] + yy, r as u8, gg as u8, b as u8, 1.0);
            }
        }
        /* 1px 边框：SV 方块的上半是白的，浅色主题下没有边框等于"方块比面板大一圈" */
        self.pframe(
            g.sv[0] - 1,
            g.sv[1] - 1,
            g.sv[0] + sw,
            g.sv[1] + sh,
            1,
            pal.edge,
        );
        /* 取色环：黑边 + 白圈 + 中心实色。只画一种颜色的话，总有一半色域会糊掉。 */
        let mx = g.sv[0] + (ss * (sw - 1) as f32).round() as i32;
        let my = g.sv[1] + ((1.0 - vv) * (sh - 1) as f32).round() as i32;
        let (fx, fy) = (mx as f32 + 0.5, my as f32 + 0.5);
        self.pdisc_aa(fx, fy, 5.5, 0x000000);
        self.pdisc_aa(fx, fy, 4.5, 0xFFFFFF);
        self.pdisc_aa(fx, fy, 3.0, hsv_to_rgb(hh, ss, vv));

        /* ② 色相条：0→359 逐像素。359 与 0 几乎同色，所以两端看不出接缝。 */
        let hw = g.hue[2].max(2);
        let hht = g.hue[3].max(1);
        for xx in 0..hw {
            let t = xx as f32 / (hw - 1) as f32;
            let (r, gg, b) = hsv_rgb_f(t * 359.0, 1.0, 1.0);
            for yy in 0..hht {
                self.put(g.hue[0] + xx, g.hue[1] + yy, r as u8, gg as u8, b as u8, 1.0);
            }
        }
        self.pframe(
            g.hue[0] - 1,
            g.hue[1] - 1,
            g.hue[0] + hw,
            g.hue[1] + hht,
            1,
            pal.edge,
        );
        /* 当前色相：2px 白竖线，两侧各压 1px 黑边（纯白线压在黄带上会隐形），
           上下各探出条外 2px —— 条本身只有 12px 高，线不外探就看不出它指哪儿。 */
        let hx = g.hue[0] + (hh / 359.0 * (hw - 1) as f32).round() as i32;
        let (t0, t1) = (g.hue[1] - 2, g.hue[1] + hht + 2);
        self.pfill(hx - 1, t0, hx + 1, t1, 0xFFFFFF);
        self.pfill(hx - 2, t0, hx - 1, t1, 0x000000);
        self.pfill(hx + 1, t0, hx + 2, t1, 0x000000);

        /* ③ 底部一行：当前色小色块 + `#RRGGBB` */
        let swr = g.swatch;
        self.pfill(swr[0], swr[1], swr[0] + swr[2], swr[1] + swr[3], pal.edge_out);
        self.pfill(
            swr[0] + 1,
            swr[1] + 1,
            swr[0] + swr[2] - 1,
            swr[1] + swr[3] - 1,
            cur,
        );
        let hex_s = format!(
            "#{:02X}{:02X}{:02X}",
            (cur >> 16) & 0xFF,
            (cur >> 8) & 0xFF,
            cur & 0xFF
        );
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        let u: Vec<u16> = hex_s.encode_utf16().collect();
        unsafe {
            /* -13 与 `draw_drop` / `draw_more` 同号：同一块屏幕上的字必须同字号，
               否则相邻两块面板的字会"打架"（差 1px 都看得出来）。 */
            let f = CreateFontW(-13, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f);
            SetBkMode(self.mem, TRANSPARENT);
            SetTextColor(self.mem, rgb(pal.icon));
            let mut rc = RectPos {
                left: g.hex[0],
                top: g.hex[1],
                right: g.hex[0] + g.hex[2],
                bottom: g.hex[1] + g.hex[3],
            };
            DrawTextW(self.mem, u.as_ptr(), u.len() as i32, &mut rc, 0x20 | 0x4);
            SelectObject(self.mem, oldf);
            DeleteObject(f);
        }

        /* ④ 预设格 2×10（格距复用主色板）：当前色画一圈强调色环。
           浅色格必须描 1px 灰边，否则白格在白卡片上是一个洞（主色板同款处理）。 */
        let pr = g.palette;
        for (i, pc) in PALETTE.iter().enumerate() {
            let col = i as i32 % PAL_COLS;
            let row = i as i32 / PAL_COLS;
            let sx = pr[0] + col * (PAL_CELL + PAL_GAP);
            let sy = pr[1] + row * (PAL_CELL + PAL_GAP);
            self.pfill(sx, sy, sx + PAL_CELL, sy + PAL_CELL, 0x7F7F7F);
            self.pfill(sx + 1, sy + 1, sx + PAL_CELL - 1, sy + PAL_CELL - 1, *pc);
            if *pc == cur {
                self.pframe(
                    sx - 1,
                    sy - 1,
                    sx + PAL_CELL + 1,
                    sy + PAL_CELL + 1,
                    1,
                    pal.active,
                );
            }
        }
        self.solidify([bx - 1, by - 1, bw + 2, bh + 2]);
    }

    /// 主条 / 二级条的悬停跟踪。返回是否变了（需要重绘）。
    ///
    /// 托盘那套"110ms 展开 / 190ms 收起"的状态机随托盘一起删掉了 ——
    /// 二级条是**常驻**的（跟着当前工具走），没有开合，也就没有超时。
    fn update_bar_hover(&mut self, x: i32, y: i32) -> bool {
        let mut changed = false;
        if !self.has_sel() {
            /* ⚠ 已知 smell（QA 2026-12-03 扫出，**HEAD 就有、与本轮无关**）：
               这里和 `on_mouse` 抬起段那个 `take()` 短路是同一个形态 —— `self.hover`
               为 Some 时 `||` 短路，后面那句 `subbar_hover.take()` 不执行，于是
               `subbar_hover` 可能多留一帧（下一次 `render` 里 `subbar[2] == 0`
               会让它自然清掉，所以肉眼看不出来）。
               **故意不在本轮改**：它会把本轮的 diff 牵扯到一段无关行为上，
               冻结期的改动面每大一行，复判成本就多一分。要收拾它请单开一轮，
               改法是两行：先各 `take()` 到局部变量，再合并判断。 */
            if self.hover.take().is_some() || self.subbar_hover.take().is_some() {
                changed = true;
            }
            return changed;
        }
        let hit = self
            .bar_hit(x, y)
            .filter(|i| !matches!(self.bar_item(*i), BarKind::Sep));
        if self.hover != hit {
            self.hover = hit;
            changed = true;
        }
        /* 复制格右段：悬停时才会画 ▾（实拍常态没有 ▾，所以只在悬停时出现） */
        let more = self.copy_more_hit(x, y);
        if self.more_hover != more {
            self.more_hover = more;
            changed = true;
        }
        /* 二级条里悬停的是第几格（画悬停底用）。**只查一次** `subbar_hit`：
           查两次既慢又可能出现"两次结果不同"的鬼故事（鼠标在两格之间时）。 */
        let sh = match self.subbar_hit(x, y) {
            None | Some(SubKind::Sep) => None,
            Some(k) => {
                let (items, _) = self.subbar_items();
                items.iter().position(|(kk, _)| *kk == k)
            }
        };
        if self.subbar_hover != sh {
            self.subbar_hover = sh;
            changed = true;
        }
        /* 「更多」面板里悬停的是第几行。面板开着时它比主条/二级条优先 ——
           它叠在二者上面，鼠标在面板里时不应再点亮底下的格子。 */
        let rh = if self.more_open && self.more[2] > 0 {
            let r = self.more_hit(x, y);
            /* 鼠标进面板了就把主条/二级条的悬停清掉（面板是浮层，盖着它们） */
            if r.is_some() || inside(self.more, x, y) {
                if self.hover.take().is_some() {
                    changed = true;
                }
                if self.subbar_hover.take().is_some() {
                    changed = true;
                }
            }
            r
        } else {
            None
        };
        if self.more_row != rh {
            self.more_row = rh;
            changed = true;
        }
        changed
    }

    /// WM_TIMER 到点：提示条到点消失。返回是否需要重绘。
    fn tick(&mut self) -> bool {
        if let Some((_, at)) = &self.notice {
            /* 存活时长按次给（`notice_ttl`）：长横幅 2600ms、光标旁的小胶囊 900ms */
            if at.elapsed() >= std::time::Duration::from_millis(self.notice_ttl) {
                self.notice = None;
                self.notice_at = None;
                self.notice_ttl = NOTICE_MS;
                return true;
            }
        }
        false
    }

    /* ---------- 像素原语 ----------

       为什么不用 GDI 的 Line/Rectangle/画笔：实测在 layered DIB 上，GDI 的
       pen/brush 状态会残留（同一批调用里只有后半段生效），工具栏一半图标画不出来。
       直接写 DIB 内存没有这个问题，而且抗锯齿、线宽完全可控（40 行代码的事）。 */
    fn pput(&mut self, x: i32, y: i32, c: u32) {
        let (r, g, b) = (
            ((c >> 16) & 0xFF) as u8,
            ((c >> 8) & 0xFF) as u8,
            (c & 0xFF) as u8,
        );
        self.put(x, y, r, g, b, 1.0);
    }

    fn pfill(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: u32) {
        for y in y0..y1 {
            for x in x0..x1 {
                self.pput(x, y, c);
            }
        }
    }

    /// 带透明度的实心矩形（柔影、半透明底用）
    fn pfill_a(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: u32, a: f32) {
        let (r, g, b) = (
            ((c >> 16) & 0xFF) as u8,
            ((c >> 8) & 0xFF) as u8,
            (c & 0xFF) as u8,
        );
        for y in y0..y1 {
            for x in x0..x1 {
                self.put(x, y, r, g, b, a);
            }
        }
    }

    /* ---------- 抗锯齿原语（图标专用） ----------

       像素直绘是无抗锯齿的：斜线是阶梯、圆边是锯齿，放大到 31px 按钮里就很"糙"
       （owner 2026-11-18「画出来的太丑」）。这里补一层**覆盖率绘制**：
       按"像素中心到图形边缘的距离"给 alpha，边缘 1px 内平滑过渡。
       代价是每个图标几千次浮点 —— 12 个图标合计不到 0.5ms，60fps 预算内。

       只给图标用。工具栏底、圆角、选中块仍走硬边 `pfill_round`：
       那些是 34px 高的大色块，1px 台阶看不出来，没必要为它做距离场。 */

    /// 按覆盖率叠加一个像素（cov = 该像素被图形盖住的比例）
    fn put_cov(&mut self, x: i32, y: i32, c: u32, cov: f32) {
        let a = cov.clamp(0.0, 1.0);
        if a <= 0.002 {
            return;
        }
        let (r, g, b) = (
            ((c >> 16) & 0xFF) as u8,
            ((c >> 8) & 0xFF) as u8,
            (c & 0xFF) as u8,
        );
        self.put(x, y, r, g, b, a);
    }

    /// 抗锯齿线段（圆头由距离场天然得到）
    fn pline_aa(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, w: f32, c: u32) {
        let r = (w * 0.5).max(0.5);
        let pad = r + 1.0;
        let minx = (x0.min(x1) - pad).floor() as i32;
        let maxx = (x0.max(x1) + pad).ceil() as i32;
        let miny = (y0.min(y1) - pad).floor() as i32;
        let maxy = (y0.max(y1) + pad).ceil() as i32;
        for y in miny..=maxy {
            for x in minx..=maxx {
                let d = dist_seg(x as f32 + 0.5, y as f32 + 0.5, x0, y0, x1, y1);
                let cov = r + 0.5 - d;
                if cov > 0.0 {
                    self.put_cov(x, y, c, cov);
                }
            }
        }
    }

    fn pframe_aa(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, w: f32, c: u32) {
        self.pline_aa(x0, y0, x1, y0, w, c);
        self.pline_aa(x0, y1, x1, y1, w, c);
        self.pline_aa(x0, y0, x0, y1, w, c);
        self.pline_aa(x1, y0, x1, y1, w, c);
    }

    /// 半透明抗锯齿线段（图标的 `.55` 部件用）
    fn pline_aa_a(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, w: f32, c: u32, a: f32) {
        let r = (w * 0.5).max(0.5);
        let pad = r + 1.0;
        let minx = (x0.min(x1) - pad).floor() as i32;
        let maxx = (x0.max(x1) + pad).ceil() as i32;
        let miny = (y0.min(y1) - pad).floor() as i32;
        let maxy = (y0.max(y1) + pad).ceil() as i32;
        for y in miny..=maxy {
            for x in minx..=maxx {
                let d = dist_seg(x as f32 + 0.5, y as f32 + 0.5, x0, y0, x1, y1);
                let cov = r + 0.5 - d;
                if cov > 0.0 {
                    self.put_cov(x, y, c, cov * a);
                }
            }
        }
    }

    /// **一条 polyline 一次性抗锯齿描边**（真 round join + round cap）—— AM-0004 R4。
    ///
    /// 为什么不能复用 `pline_aa`：它按**单段**算距离，折点处相邻两段各画一次、
    /// 覆盖率被叠加两次 → 折点比直段更实，肉眼看到的就是"糊 / 脏 / 起疙瘩"。
    /// 图标在 20px 下只有 1.5px 线宽，这个"更实"特别明显。
    /// 这里对**整条折线**取 `min(距离)`，一个像素只混合一次。
    ///
    /// **只给 `draw_icon` 用。** `pline_aa` 还被标注画线（用户自己画的箭头/直线/铅笔）、
    /// 选中环、粗细胶囊在用 —— 动它等于改**标注**观感，超出本变更范围（AC-21 ③）。
    ///
    /// **单段**折线（`line` / `chevron` / 各矩形边）直接委托给 `pline_aa` / `pline_aa_a`，
    /// 因此结果与旧实现**逐像素等价**（`min` 在单段上退化成单段距离）。这不是"换一套观感"，
    /// 是"把折点修对"。
    fn ppolyline_aa(&mut self, pts: &[(f32, f32)], w: f32, c: u32, a: f32) {
        if pts.len() < 2 {
            return;
        }
        /* 单段：委托旧原语 —— 这样"等价"是**结构上**保证的，不是靠两处公式长得像。 */
        if pts.len() == 2 {
            if a >= 0.999 {
                self.pline_aa(pts[0].0, pts[0].1, pts[1].0, pts[1].1, w, c);
            } else {
                self.pline_aa_a(pts[0].0, pts[0].1, pts[1].0, pts[1].1, w, c, a);
            }
            return;
        }
        let r = (w * 0.5).max(0.5);
        let pad = r + 1.0;
        let mut minx = f32::MAX;
        let mut miny = f32::MAX;
        let mut maxx = f32::MIN;
        let mut maxy = f32::MIN;
        for p in pts {
            minx = minx.min(p.0);
            maxx = maxx.max(p.0);
            miny = miny.min(p.1);
            maxy = maxy.max(p.1);
        }
        for y in (miny - pad).floor() as i32..=(maxy + pad).ceil() as i32 {
            for x in (minx - pad).floor() as i32..=(maxx + pad).ceil() as i32 {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                /* 折点处取整条折线的最小距离 = 只混一次（这就是 R4 的全部内容） */
                let mut d = f32::MAX;
                for seg in pts.windows(2) {
                    let dd = dist_seg(px, py, seg[0].0, seg[0].1, seg[1].0, seg[1].1);
                    if dd < d {
                        d = dd;
                    }
                }
                let cov = r + 0.5 - d;
                if cov > 0.0 {
                    if a >= 0.999 {
                        self.put_cov(x, y, c, cov);
                    } else {
                        self.put_cov(x, y, c, cov * a);
                    }
                }
            }
        }
    }

    /// 实心圆
    fn pdisc_aa(&mut self, cx: f32, cy: f32, rad: f32, c: u32) {
        let pad = rad + 1.0;
        for y in (cy - pad).floor() as i32..=(cy + pad).ceil() as i32 {
            for x in (cx - pad).floor() as i32..=(cx + pad).ceil() as i32 {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                let cov = rad + 0.5 - d;
                if cov > 0.0 {
                    self.put_cov(x, y, c, cov);
                }
            }
        }
    }

    /// 圆环（椭圆用 `pring_aa_xy_a`）
    fn pring_aa(&mut self, cx: f32, cy: f32, rad: f32, lw: f32, c: u32) {
        self.pring_aa_xy_a(cx, cy, rad, rad, lw, c, 1.0);
    }

    /// 椭圆环：`radx`/`rady` 两个半径。用归一化距离判断厚度，
    /// 比"参数化取 64 段短线"更稳（短线段在扁椭圆上会露接缝）。
    /// `a` 是整体透明度（模糊图标的渐隐外环用）。
    fn pring_aa_xy_a(&mut self, cx: f32, cy: f32, radx: f32, rady: f32, lw: f32, c: u32, a: f32) {
        let r = (lw * 0.5).max(0.5);
        let pad = r + 1.0;
        let (rx, ry) = (radx.max(0.5), rady.max(0.5));
        for y in (cy - ry - pad).floor() as i32..=(cy + ry + pad).ceil() as i32 {
            for x in (cx - rx - pad).floor() as i32..=(cx + rx + pad).ceil() as i32 {
                let dx = (x as f32 + 0.5 - cx) / rx;
                let dy = (y as f32 + 0.5 - cy) / ry;
                /* 归一化椭圆距离 → 近似还原成像素距离（乘以较小半径），判断环厚 */
                let k = (dx * dx + dy * dy).sqrt();
                let d = (k - 1.0) * rx.min(ry);
                let cov = r + 0.5 - d.abs();
                if cov > 0.0 {
                    self.put_cov(x, y, c, cov * a);
                }
            }
        }
    }

    /// 实心多边形（4×4 超采样）。图形都很小，超采样比"算边缘覆盖率"简单且够准。
    fn ppoly_aa(&mut self, pts: &[(f32, f32)], c: u32) {
        if pts.len() < 3 {
            return;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (x, y) in pts {
            x0 = x0.min(*x);
            y0 = y0.min(*y);
            x1 = x1.max(*x);
            y1 = y1.max(*y);
        }
        for y in (y0 - 1.0).floor() as i32..=(y1 + 1.0).ceil() as i32 {
            for x in (x0 - 1.0).floor() as i32..=(x1 + 1.0).ceil() as i32 {
                let mut hits = 0;
                for sy in 0..4 {
                    for sx in 0..4 {
                        let px = x as f32 + (sx as f32 + 0.5) / 4.0;
                        let py = y as f32 + (sy as f32 + 0.5) / 4.0;
                        if point_in_poly(px, py, pts) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.put_cov(x, y, c, hits as f32 / 16.0);
                }
            }
        }
    }

    /// 实心多边形（可带整体透明度，给图标的半透明部件用）
    fn ppoly_aa_a(&mut self, pts: &[(f32, f32)], c: u32, alpha: f32) {
        if pts.len() < 3 || alpha <= 0.002 {
            return;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (x, y) in pts {
            x0 = x0.min(*x);
            y0 = y0.min(*y);
            x1 = x1.max(*x);
            y1 = y1.max(*y);
        }
        for y in (y0 - 1.0).floor() as i32..=(y1 + 1.0).ceil() as i32 {
            for x in (x0 - 1.0).floor() as i32..=(x1 + 1.0).ceil() as i32 {
                let mut hits = 0;
                for sy in 0..4 {
                    for sx in 0..4 {
                        let px = x as f32 + (sx as f32 + 0.5) / 4.0;
                        let py = y as f32 + (sy as f32 + 0.5) / 4.0;
                        if point_in_poly(px, py, pts) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.put_cov(x, y, c, hits as f32 / 16.0 * alpha);
                }
            }
        }
    }

    /// 虚线描边（`blur` 图标的外环：dash 1.6 / gap 3.2，viewBox 单位）
    fn pstroke_dashed(&mut self, pts: &[(f32, f32)], w: f32, c: u32, dash: f32, gap: f32) {
        if pts.len() < 2 {
            return;
        }
        let period = (dash + gap).max(0.01);
        let mut acc = 0.0f32; // 沿折线累计的弧长
        for seg in pts.windows(2) {
            let (ax, ay) = seg[0];
            let (bx, by) = seg[1];
            let len = ((bx - ax).powi(2) + (by - ay).powi(2)).sqrt();
            if len < 1e-5 {
                continue;
            }
            let step = 1.0f32; // 每 1 单位再判一次虚实
            let n = (len / step).ceil() as i32;
            for k in 0..n {
                let t0 = k as f32 / n as f32;
                let t1 = (k + 1) as f32 / n as f32;
                let phase = (acc + len * t0) % period;
                if phase < dash {
                    self.pline_aa(
                        ax + (bx - ax) * t0,
                        ay + (by - ay) * t0,
                        ax + (bx - ax) * t1,
                        ay + (by - ay) * t1,
                        w,
                        c,
                    );
                }
            }
            acc += len;
        }
    }

    /// 圆角矩形填充。
    ///
    /// 为什么自己算而不是画"四个圆 + 两个矩形"拼：拼接会在圆与矩形的接缝处留下
    /// 一列重复像素（半透明时尤其明显，出现一道竖纹）。逐行算左右内缩只多 6 行代码，
    /// 而且**同一条曲线**能直接给柔影复用（透明度版）。
    /// 没有抗锯齿：半径只有 8px、屏幕上是 1px 台阶，肉眼看不出来，但省掉一张 mask。
    fn pfill_round(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, r: i32, c: u32) {
        self.pfill_round_a(x0, y0, x1, y1, r, c, 1.0);
    }

    /// 圆角矩形**描边**（1px 内描边 / 选中环）。
    ///
    /// 没有现成的"圆角环"原语：`pring_aa` 只画正圆，`pframe` 只画直角。
    /// 这里把圆角矩形的轮廓按 4 段直线 + 4 段 1/4 圆弧采样成折线，逐段 `pline_aa_a`，
    /// 好处是粗细和抗锯齿跟图标线条完全一致，不会出现"框比图标糙"的割裂感。
    fn pstroke_round_a(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, r: i32, c: u32, a: f32) {
        let (fx0, fy0) = (x0 as f32 + 0.5, y0 as f32 + 0.5);
        let (fx1, fy1) = (x1 as f32 - 0.5, y1 as f32 - 0.5);
        let rf = (r as f32 - 0.5).max(0.0);
        let mut pts: Vec<(f32, f32)> = Vec::with_capacity(40);
        /* 四个角：右下 → 左下 → 左上 → 右上，顺时针采样 90° */
        let corners = [
            (fx1 - rf, fy1 - rf, 0.0_f32),
            (fx0 + rf, fy1 - rf, 90.0),
            (fx0 + rf, fy0 + rf, 180.0),
            (fx1 - rf, fy0 + rf, 270.0),
        ];
        for (cx, cy, a0) in corners {
            for k in 0..=6 {
                let deg = a0 + 90.0 * (k as f32 / 6.0);
                let rad = deg.to_radians();
                pts.push((cx + rf * rad.cos(), cy + rf * rad.sin()));
            }
        }
        for w in pts.windows(2) {
            self.pline_aa_a(w[0].0, w[0].1, w[1].0, w[1].1, 1.0, c, a);
        }
    }

    fn pfill_round_a(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, r: i32, c: u32, a: f32) {
        let r = r.min((x1 - x0) / 2).min((y1 - y0) / 2).max(0);
        let rr = r as f32;
        for y in y0..y1 {
            /* 像素中心到圆心的纵向距离；只有落在上下两个 r 区间里才需要缩进 */
            let dy = if y < y0 + r {
                (y0 + r) as f32 - (y as f32 + 0.5)
            } else if y >= y1 - r {
                (y as f32 + 0.5) - (y1 - r) as f32
            } else {
                0.0
            };
            let inset = if dy > 0.0 {
                (rr - (rr * rr - dy * dy).max(0.0).sqrt()).round() as i32
            } else {
                0
            };
            if x1 - inset > x0 + inset {
                self.pfill_a(x0 + inset, y, x1 - inset, y + 1, c, a);
            }
        }
    }

    fn pline(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, lw: i32, c: u32) {
        self.pline_a(x0, y0, x1, y1, lw, c, 1.0);
    }

    /// 粗线（`a` = 每次落笔的不透明度）。
    ///
    /// ⚠️ **荧光笔不再走这里**（AM-0008）：它是"沿线段每一步盖一个 lw×lw 方章"，
    /// 相邻两步重叠 lw-1 列，`a < 1` 时同一像素会被混 lw 次 —— 薄色堆成实心 + 斑块。
    /// 荧光笔改走 `marker_stroke`（本笔去重 + 逐像素混一次）。
    /// 现在只有 `pline` 用 `a = 1.0` 调它，以及图标绘制调 `pline_a(...)` 画半透明部件。
    fn pline_a(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, lw: i32, c: u32, a: f32) {
        let dx = (x1 - x0).abs();
        let dy = (y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx - dy;
        let (mut x, mut y) = (x0, y0);
        let h = lw.max(1) / 2;
        let (cr, cg, cb) = (
            ((c >> 16) & 0xFF) as u8,
            ((c >> 8) & 0xFF) as u8,
            (c & 0xFF) as u8,
        );
        loop {
            for yy in (y - h)..(y - h + lw.max(1)) {
                for xx in (x - h)..(x - h + lw.max(1)) {
                    self.put(xx, yy, cr, cg, cb, a);
                }
            }
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 > -dy {
                err -= dy;
                x += sx;
            }
            if e2 < dx {
                err += dx;
                y += sy;
            }
        }
    }

    fn pframe(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, lw: i32, c: u32) {
        self.pline(x0, y0, x1, y0, lw, c);
        self.pline(x0, y1, x1, y1, lw, c);
        self.pline(x0, y0, x0, y1, lw, c);
        self.pline(x1, y0, x1, y1, lw, c);
    }

    fn pellipse(&mut self, cx: i32, cy: i32, rx: i32, ry: i32, lw: i32, c: u32) {
        let steps = 72;
        let mut prev: Option<(i32, i32)> = None;
        for i in 0..=steps {
            let a = i as f32 / steps as f32 * std::f32::consts::TAU;
            let x = cx + (rx as f32 * a.cos()).round() as i32;
            let y = cy + (ry as f32 * a.sin()).round() as i32;
            if let Some((px, py)) = prev {
                self.pline(px, py, x, y, lw, c);
            }
            prev = Some((x, y));
        }
    }

    /// 实心椭圆（形状填充用）：逐行算 x 跨度再叠 20% 透明色。
    /// 不用 GDI 的 Ellipse + 画刷：这块 layered DIB 上画刷状态会残留（见像素原语那段的说明）。
    fn fill_ellipse(&mut self, cx: i32, cy: i32, rx: i32, ry: i32, c: u32, a: f32) {
        if rx <= 0 || ry <= 0 {
            return;
        }
        for dy in -ry..=ry {
            let t = 1.0 - (dy as f32 / ry as f32).powi(2);
            if t <= 0.0 {
                continue;
            }
            let dx = (rx as f32 * t.sqrt()).round() as i32;
            if dx <= 0 {
                continue;
            }
            self.pfill_a(cx - dx, cy + dy, cx + dx, cy + dy + 1, c, a);
        }
    }

    /// 实心多边形（扫描线）
    fn ppoly(&mut self, pts: &[(i32, i32)], c: u32) {
        let (mut lo, mut hi) = (i32::MAX, i32::MIN);
        for (_, y) in pts {
            lo = lo.min(*y);
            hi = hi.max(*y);
        }
        for y in lo..=hi {
            let mut xs: Vec<f32> = Vec::new();
            for i in 0..pts.len() {
                let (x0, y0) = pts[i];
                let (x1, y1) = pts[(i + 1) % pts.len()];
                if (y0 <= y && y1 > y) || (y1 <= y && y0 > y) {
                    let t = (y - y0) as f32 / (y1 - y0) as f32;
                    xs.push(x0 as f32 + t * (x1 - x0) as f32);
                }
            }
            xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut i = 0;
            while i + 1 < xs.len() {
                let a = xs[i].round() as i32;
                let b = xs[i + 1].round() as i32;
                if b > a {
                    self.pfill(a, y, b, y + 1, c);
                }
                i += 2;
            }
        }
    }

    /// 主工具条。配色与层次见 `Palette` 那一段。
    ///
    /// 三种格态（实拍 + 手感）：
    /// · 选中 = **实心强调色直角满格 + 白图标**（Snipaste 就是这样，不是"淡底 + 彩图标"）；
    /// · 悬停 = 圆角 3 的 hover 底；· 按下 = 再压一档的 press 底 + 图标下移 1px。
    fn draw_bar(&mut self) {
        let [x, y, w, h] = self.bar;
        self.snip_plate(x, y, w, h, BAR_RADIUS);

        for i in 0..self.bar_len() {
            let k = self.bar_item(i);
            let ix = self.bar_item_x(i);
            let iw = bar_w(k);
            let hover = self.hover == Some(i);
            let press = self.press == Some(i);
            match k {
                BarKind::Sep => {
                    /* 实拍：1px 竖线，上下各内缩 11（条高 40 里就 18 高） */
                    let px = ix + iw / 2;
                    self.pfill(px, y + 11, px + 1, y + h - 11, self.pal.sep);
                }
                BarKind::Tool(_) => {
                    let active = self.cell_active(k);
                    if active {
                        self.pfill(ix, y, ix + iw, y + h, self.pal.active);
                    } else if press {
                        self.pfill(ix + 2, y + 2, ix + iw - 2, y + h - 2, self.pal.press);
                    } else if hover {
                        self.pfill_round(
                            ix + 2,
                            y + 2,
                            ix + iw - 2,
                            y + h - 2,
                            BTN_RADIUS,
                            self.pal.hover,
                        );
                    }
                    let t = self.cell_tool(k).unwrap_or(Tool::Rect);
                    let ink = if active { self.pal.sel_ink } else { self.pal.icon };
                    let cx = ix + iw / 2;
                    let cy = y + h / 2 + i32::from(press);
                    if matches!(k, BarKind::Tool(Tool::Rect)) {
                        /* 形状格画"矩形+椭圆"的合成图标（实拍如此） */
                        let cellbg = if active {
                            self.pal.active
                        } else if press {
                            self.pal.press
                        } else if hover {
                            self.pal.hover
                        } else {
                            self.pal.bg
                        };
                        self.shape_icon_px(cx as f32, cy as f32, 20.0, ink, cellbg);
                    } else {
                        self.icon_px(cx, cy, t, ink);
                    }
                }
                BarKind::Act(a) => {
                    if press {
                        self.pfill(ix + 2, y + 2, ix + iw - 2, y + h - 2, self.pal.press);
                    } else if hover {
                        if a == "cancel" {
                            /* 取消是唯一带危险色的格子：悬停 = danger 14% */
                            self.pfill_round_a(
                                ix + 2,
                                y + 2,
                                ix + iw - 2,
                                y + h - 2,
                                BTN_RADIUS,
                                self.pal.danger,
                                0.14,
                            );
                        } else {
                            self.pfill_round(
                                ix + 2,
                                y + 2,
                                ix + iw - 2,
                                y + h - 2,
                                BTN_RADIUS,
                                self.pal.hover,
                            );
                        }
                    }
                    if a == "copy" {
                        /* 复制格**一格两用**：左 26px = 复制到剪贴板，右 14px = 展开输出菜单。
                           实拍里这一格没有 ▾，所以 ▾ 与那条 1px 分隔线**只在悬停时画** ——
                           常态像素与 Snipaste 一致，悬停时才多出"还能展开"的提示。 */
                        let lw = iw - Self::COPY_MORE_W;
                        self.act_px(
                            ix + lw / 2,
                            y + h / 2 + i32::from(press),
                            "copy",
                            self.pal.icon,
                        );
                        if hover || self.more_hover {
                            let sx = ix + lw;
                            self.pfill(sx, y + 11, sx + 1, y + h - 11, self.pal.sep);
                            /* 中点 = `y + h/2`。**别写成 `(y + h)/2`** —— 那算的是
                               "条顶与条高之和的一半"（绝对坐标混进高度），
                               会把 ▾ 画到条上方一百多像素的截图内容里（QA 2026-12 抓到的真 bug：
                               离屏预览里 ▾ 出现在 y≈143，而条在 y=250）。 */
                            self.draw_icon(
                                (sx + Self::COPY_MORE_W / 2) as f32,
                                (y + h / 2) as f32,
                                10.0,
                                "chevron",
                                self.pal.icon,
                            );
                        }
                    } else {
                        /* 没有可撤/可重做的操作时图标**置灰**（实拍 `s-right.png` 里
                           撤销/重做就是灰的）。只改墨色，不改"能不能点"——
                           点一下仍然是无害的空操作。 */
                        let empty = (a == "undo" && self.ops.is_empty())
                            || (a == "redo" && self.redo.is_empty());
                        let ink = if a == "cancel" && (hover || press) {
                            self.pal.danger
                        } else if empty {
                            self.pal.text3
                        } else {
                            self.pal.icon
                        };
                        self.act_px(ix + iw / 2, y + h / 2 + i32::from(press), a, ink);
                    }
                }
            }
        }
        /* 图标是像素直绘（alpha 由 put 写满），但主条上还有分隔线等元素；一并固化更省心 */
        self.solidify([x, y, w, h]);
    }

    /// Snipaste 的卡片底：**1px 实描边 + 实底**（实拍：底 #F2F2F2、边 #2080F0、圆角 3）。
    ///
    /// 与 `bar_plate` 的区别：那个是本软件主界面的四层卡片（外沿 + 内描边 + 柔影），
    /// Snipaste 的工具栏只有一层边、影子淡到几乎看不见。两个都留着 ——
    /// 菜单 / 提示面板 / 快捷键卡片仍走 `bar_plate`，工具栏与二级条走这一个。
    fn snip_plate(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32) {
        let (x1, y1) = (x + w, y + h);
        /* 很轻的影子：浅色底压在白色截图内容上时，靠它分出"浮起来"的一点点层次 */
        self.pfill_round_a(x - 1, y + 1, x1 + 1, y1 + 3, r + 1, 0x000000, 0.10);
        self.pfill_round(x - 1, y - 1, x1 + 1, y1 + 1, r + 1, self.pal.bar_edge);
        self.pfill_round(x, y, x1, y1, r, self.pal.bg);
    }

    /// 棋盘格图标（"填充"开关 / 橡皮擦的"大小"）：Snipaste 用"透明棋盘格"表示填充，
    /// 所以这里画的是 3px 交错小格，不是实心方块。
    fn checker_px(&mut self, x: i32, y: i32, w: i32, h: i32, cell: i32, ink: u32, bg: u32) {
        self.pfill(x, y, x + w, y + h, bg);
        let mut j = 0;
        let mut yy = y;
        while yy < y + h {
            let mut i = 0;
            let mut xx = x;
            while xx < x + w {
                if (i + j) % 2 == 0 {
                    self.pfill(xx, yy, (xx + cell).min(x + w), (yy + cell).min(y + h), ink);
                }
                i += 1;
                xx += cell;
            }
            j += 1;
            yy += cell;
        }
        /* 1px 边框：浅色主题下棋盘格自己会"融"进 #f2f2f2 底，必须有边 */
        self.pframe(x - 1, y - 1, x + w + 1, y + h + 1, 1, ink);
    }

    /// 二级选项条：一条底 + 若干格。格子矩形全部来自 `subbar_items()`（与 `subbar_hit` 同源）。
    fn draw_subbar(&mut self) {
        if self.subbar[2] <= 0 || !self.has_sel() {
            return;
        }
        let [bx, by, bw, bh] = self.subbar;
        self.snip_plate(bx, by, bw, bh, BAR_RADIUS);
        let (items, _) = self.subbar_items();
        let ink = self.pal.icon;
        /* (矩形, 文本, 粗体, 斜体, 字号px, 颜色) —— 颜色必须逐项带：
           B / I 选中时底是实心蓝，字只能用白，统一用图标墨色会在蓝底上"消失"。 */
        let mut need_text: Vec<([i32; 4], String, bool, bool, i32, u32)> = Vec::new();
        for (n, (k, r)) in items.iter().enumerate() {
            let (ix, iy, iw, ih) = (bx + r[0], by + r[1], r[2], r[3]);
            let hover = self.subbar_hover == Some(n);
            match *k {
                SubKind::Sep => {
                    let px = ix + iw / 2;
                    self.pfill(px, iy + 11, px + 1, iy + ih - 11, self.pal.sep);
                }
                SubKind::Tip => {
                    /* 笔尖预览：蓝底 + 白圆点。直径 = **这个工具真实的笔尖直径**按
                       它自己的区间归一化（`tip_diameter`）—— 老公式这里一饱和，
                       荧光笔滚轮就彻底"看不见反应"了。

                       ⚠️ **预览故意画实色**（`pal.sel_ink` + `pdisc_aa`），不跟着荧光笔
                       做半透明：这一格只有 40×34，圆点最大 18px，半透明压在蓝底上
                       就是一团糊 —— "看得清"比"和画布上一致"重要。 */
                    self.pfill(ix, iy, ix + iw, iy + ih, self.pal.active);
                    let d = self.tip_diameter();
                    self.pdisc_aa(
                        (ix + iw / 2) as f32,
                        (iy + ih / 2) as f32,
                        d as f32 / 2.0,
                        self.pal.sel_ink,
                    );
                }
                SubKind::Fill => {
                    if hover {
                        self.pfill_round(
                            ix + 2,
                            iy + 2,
                            ix + iw - 2,
                            iy + ih - 2,
                            BTN_RADIUS,
                            self.pal.hover,
                        );
                    }
                    if self.tool == Tool::Eraser {
                        /* 橡皮擦：这一格是"大小"，画一条粗细会变的线（实拍就是棋盘格，
                           悬停气泡报数值）。用棋盘格 + 一条粗线，两个语义都占住。 */
                        self.checker_px(ix + 9, iy + 13, 20, 14, 3, ink, self.pal.bg);
                    } else if self.fill {
                        /* 填充开着 = 实心方块（视觉上"这一格满了"） */
                        self.pfill_round(ix + 10, iy + 12, ix + 30, iy + 28, 2, ink);
                    } else {
                        self.checker_px(ix + 10, iy + 13, 20, 14, 3, ink, self.pal.bg);
                    }
                }
                SubKind::Shape(t) => {
                    let on = self.shape == t;
                    if on {
                        self.pfill(ix, iy, ix + iw, iy + ih, self.pal.active);
                    } else if hover {
                        self.pfill_round(
                            ix + 2,
                            iy + 2,
                            ix + iw - 2,
                            iy + ih - 2,
                            BTN_RADIUS,
                            self.pal.hover,
                        );
                    }
                    let c = if on { self.pal.sel_ink } else { ink };
                    let cx = (ix + iw / 2) as f32;
                    let cy = (iy + ih / 2) as f32;
                    if t == Tool::Rect {
                        self.pframe_aa(cx - 9.0, cy - 7.0, cx + 9.0, cy + 7.0, 1.5, c);
                    } else {
                        self.pring_aa(cx, cy, 8.5, 1.5, c);
                    }
                }
                SubKind::ArrowStyle(s) => {
                    if hover {
                        self.pfill_round(
                            ix + 2,
                            iy + 2,
                            ix + iw - 2,
                            iy + ih - 2,
                            BTN_RADIUS,
                            self.pal.hover,
                        );
                    }
                    /* **owner ③**：这两格不再是"两种箭头"，而是
                       「头（起点）」和「尾（终点）」各自的**循环按钮** ——
                       点一下在 `EndStyle::ALL` 里走一格，当前档直接画成图标。
                       宽度沿用 0.6.11 的 54 / 40：版式实测过的数字不动
                       （`sub_bar_widths_track_the_reference` 钉着它们）。 */
                    let is_head = s == 0;
                    let st = if is_head { self.arrow_head } else { self.arrow_tail };
                    let cy = (iy + ih / 2) as f32;
                    /* 线身两端各留 8px：端点装饰要画得下，且不许贴到格子边上 */
                    let (lx, rx) = ((ix + 8) as f32, (ix + iw - 8) as f32);
                    self.pline_aa(lx, cy, rx, cy, 1.5, ink);
                    let tip = if is_head {
                        (lx as i32, cy as i32)
                    } else {
                        (rx as i32, cy as i32)
                    };
                    /* 方向：头的装饰朝左、尾的朝右。
                       ⚠️ 必须给**有长度的**向量（这里直接给线身长度）——
                       `end_shape` 会按向量长度截断箭头（0.6.11 的老规矩，
                       短线上箭头不许比线还长），传单位向量的话箭头会缩成 1px。 */
                    let dir = if is_head {
                        (lx - rx, 0.0)
                    } else {
                        (rx - lx, 0.0)
                    };
                    /* 预览线宽固定 2：格子里只有 20px 高，跟着 `width` 走会糊成一片 */
                    match end_shape(tip, dir, 2, st) {
                        /* 「无」= 什么都不画。它与「平头」的区别就靠这一点：
                           平头那条横杠一定存在，用户能看出"我点了它、它变了"。 */
                        None => {}
                        Some(EndShape::Triangle(p)) => {
                            let q: Vec<(f32, f32)> =
                                p.iter().map(|(x, y)| (*x as f32, *y as f32)).collect();
                            self.ppoly_aa(&q, ink);
                        }
                        Some(EndShape::Disc(cx2, cy2, r)) => {
                            self.pdisc_aa(cx2 as f32, cy2 as f32, r as f32, ink)
                        }
                        Some(EndShape::Bar(a, b)) => self.pline_aa(
                            a.0 as f32,
                            a.1 as f32,
                            b.0 as f32,
                            b.1 as f32,
                            1.5,
                            ink,
                        ),
                    }
                    /* 第一格更宽（54px，0.6.11 那里是个"下拉框"）：右侧补 ▾，
                       明示"这一个是可以点着换的"，否则两格长得都像静态图标。 */
                    if is_head {
                        self.draw_icon((ix + iw - 9) as f32, cy, 9.0, "chevron", self.pal.text2);
                    }
                }
                SubKind::MosaicCell => {
                    if hover {
                        self.pfill_round(
                            ix + 1,
                            iy + 3,
                            ix + iw - 1,
                            iy + ih - 3,
                            BTN_RADIUS,
                            self.pal.hover,
                        );
                    }
                    /* 一小块马赛克：4×4 交错灰格 */
                    self.checker_px(ix + 7, iy + 10, 18, 18, 5, 0x909090, 0xE8E8E8);
                    /* 右上角红点 = "当前形态是这一个"（实拍就有一个红点） */
                    self.pdisc_aa((ix + 24) as f32, (iy + 9) as f32, 3.0, 0xE02020);
                }
                SubKind::Slider => {
                    let t = (iy + ih / 2) - 2;
                    let fillx = ix + ((iw - 8) as f32 * ((self.strength - 1) as f32 / 9.0)) as i32;
                    self.pfill_round(ix, t, ix + iw - 4, t + 4, 2, 0xD8D8D8);
                    self.pfill_round(ix, t, fillx.max(ix + 2), t + 4, 2, self.pal.active);
                    /* 滑块：白底 + 蓝边（实拍 9×14） */
                    let kx = (fillx - 3).clamp(ix, ix + iw - 12);
                    self.pfill_round(kx, iy + 13, kx + 11, iy + 27, 3, 0xFFFFFF);
                    self.pstroke_round_a(kx, iy + 13, kx + 11, iy + 27, 3, self.pal.active, 1.0);
                }
                SubKind::Value => {
                    /* 数值：马赛克强度 / 文字字号。GDI 画，攒到后面统一画（省 GDI 对象） */
                    let s = self.strength.to_string();
                    need_text.push(([ix, iy, iw, ih], s, false, false, 13, ink));
                }
                SubKind::Bold | SubKind::Italic | SubKind::SizeA => {
                    let on = match *k {
                        SubKind::Bold => self.bold,
                        SubKind::Italic => self.italic,
                        /* A 钮本身不是开关，但它的下拉开着时要亮起来（表示"是我开的那一个"） */
                        _ => self.drop == Some(DropKind::Size),
                    };
                    if on {
                        self.pfill(ix, iy, ix + iw, iy + ih, self.pal.active);
                    } else if hover {
                        self.pfill_round(
                            ix + 2,
                            iy + 2,
                            ix + iw - 2,
                            iy + ih - 2,
                            BTN_RADIUS,
                            self.pal.hover,
                        );
                    }
                    let c = if on { self.pal.sel_ink } else { ink };
                    let s = match *k {
                        SubKind::Bold => "B",
                        SubKind::Italic => "I",
                        _ => "A",
                    };
                    need_text.push((
                        [ix, iy, iw, ih],
                        s.to_string(),
                        *k == SubKind::Bold,
                        *k == SubKind::Italic,
                        17,
                        c,
                    ));
                }
                SubKind::Font => {
                    let (x0, y0) = (ix + 1, iy + 5);
                    let (x1, y1) = (x0 + iw - 2, y0 + ih - 10);
                    if self.drop == Some(DropKind::Font) {
                        /* 展开中：框底换成 hover 灰，和旁边打开着的列表"连"起来 */
                        self.pfill_round(x0, y0, x1, y1, 3, 0xE8E8E8);
                    }
                    self.pfill_round(x0, y0, x1, y1, 3, 0xFDFDFD);
                    self.pstroke_round_a(x0, y0, x1, y1, 3, self.pal.edge, 1.0);
                    self.draw_icon((x1 - 12) as f32, (y0 + y1) as f32 / 2.0, 11.0, "chevron", 0x6B6B64);
                    /* 白框内的字同样写死深色（理由见上面的箭头） */
                    need_text.push((
                        [x0 + 6, y0, iw - 34, y1 - y0],
                        FONTS[self.font].to_string(),
                        false,
                        false,
                        13,
                        0x323232,
                    ));
                }
                SubKind::FontSize => {
                    let (x0, y0) = (ix + 1, iy + 5);
                    let (x1, y1) = (x0 + iw - 2, y0 + ih - 10);
                    self.pfill_round(x0, y0, x1, y1, 3, 0xFFFFFF);
                    self.pstroke_round_a(x0, y0, x1, y1, 3, self.pal.edge, 1.0);
                    self.draw_icon((x1 - 12) as f32, (y0 + y1) as f32 / 2.0, 11.0, "chevron", 0x6B6B64);
                    need_text.push((
                        [x0 + 8, y0, 30, y1 - y0],
                        TEXT_SIZES[self.text_sel.min(TEXT_SIZES.len() - 1)].to_string(),
                        false,
                        false,
                        13,
                        0x323232,
                    ));
                }
                SubKind::Swatch => {
                    /* 当前色大色块 30×30 + 右下角彩虹三角（= 内嵌取色面板的入口）。
                       悬停时在色块外圈描一圈强调色，告诉用户"这块能点"。 */
                    if hover {
                        self.pframe(ix - 2, iy + (ih - 30) / 2 - 2, ix + 32, iy + (ih - 30) / 2 + 32, 1, self.pal.active);
                    }
                    let (x0, y0) = (ix, iy + (ih - 30) / 2);
                    self.pfill(x0 - 1, y0 - 1, x0 + 31, y0 + 31, 0x222222);
                    self.pfill(x0, y0, x0 + 30, y0 + 30, self.color);
                    /* 彩虹三角：三个 7px 小三角拼成（红 / 绿 / 蓝） */
                    let (tx, ty) = (x0 + 30, y0 + 30);
                    self.ppoly(&[(tx - 9, ty), (tx, ty - 9), (tx, ty), ], 0xE01B1B);
                    self.ppoly(&[(tx - 9, ty), (tx - 9, ty - 9), (tx - 4, ty - 4)], 0x22A022);
                    self.ppoly(&[(tx - 6, ty - 9), (tx, ty - 9), (tx - 3, ty - 6)], 0x1B4BE0);
                }
                SubKind::Palette => {
                    /* 2 行 × 10 列，格 14 + 缝 2；浅色格必须描边，否则在白底上隐形 */
                    let oy = iy + (ih - PAL_H) / 2;
                    for (i, c) in PALETTE.iter().enumerate() {
                        let col = i as i32 % PAL_COLS;
                        let row = i as i32 / PAL_COLS;
                        let sx = ix + col * (PAL_CELL + PAL_GAP);
                        let sy = oy + row * (PAL_CELL + PAL_GAP);
                        self.pfill(sx, sy, sx + PAL_CELL, sy + PAL_CELL, 0x7F7F7F);
                        self.pfill(sx + 1, sy + 1, sx + PAL_CELL - 1, sy + PAL_CELL - 1, *c);
                        if *c == self.color {
                            self.pframe(sx - 1, sy - 1, sx + PAL_CELL + 1, sy + PAL_CELL + 1, 1, self.pal.active);
                        }
                    }
                }
            }
        }
        /* 文字统一画：一次建字体，画完删 —— 每格建一个 GDI 对象会拖慢整帧 */
        if !need_text.is_empty() {
            let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
            unsafe {
                SetBkMode(self.mem, TRANSPARENT);
                for (r, s, bold, italic, px, col) in need_text {
                    let f = CreateFontW(
                        -px,
                        0,
                        if italic { 120 } else { 0 },
                        0,
                        if bold { FW_BOLD } else { FW_NORMAL },
                        if italic { 1 } else { 0 },
                        0,
                        0,
                        134,
                        0,
                        0,
                        4,
                        0,
                        face.as_ptr(),
                    );
                    let oldf = SelectObject(self.mem, f);
                    SetTextColor(self.mem, rgb(col));
                    let u: Vec<u16> = s.encode_utf16().collect();
                    let mut rc = RectPos {
                        left: r[0],
                        top: r[1],
                        right: r[0] + r[2],
                        bottom: r[1] + r[3],
                    };
                    DrawTextW(self.mem, u.as_ptr(), u.len() as i32, &mut rc, 0x20 | 0x4 | 0x1);
                    SelectObject(self.mem, oldf);
                    DeleteObject(f);
                }
            }
        }
        self.solidify([bx - 1, by - 1, bw + 2, bh + 2]);
    }

    /// 主条第一格（"形状"）：**矩形 + 椭圆叠在一起**。
    ///
    /// 实拍（`.workbuddy/m0.png` 1018..1062 × 836..878 的 10× 放大）：左上是一个方框，
    /// 右下是一个椭圆，椭圆压在方框的右下角上，**椭圆内部是干净的底**（方框那两条边
    /// 在椭圆里被抠掉了）。所以这里不是"画两条路径"，而是"画框 → 用底色把椭圆那块
    /// 铺掉 → 再画椭圆环"，`bg` 必须是这一格**当前的底色**（选中蓝 / 悬停灰 / 条底色）。
    fn shape_icon_px(&mut self, cx: f32, cy: f32, size: f32, ink: u32, bg: u32) {
        /* 偏移量是**直接量实拍**来的（40×40 格子里，以格心为原点）：
           方框 x −10.3..+6.3 / y −7.2..+5.0（16.6×12.2），
           椭圆 中心 (+3.1,+3.0) 半径 7.4×5.0（14.8×10）。
           按 `size`（20）相对 21×15 的原图等比缩放，所以 24 网格那些数字不用了。 */
        let k = size / 21.0;
        self.pframe_aa(
            cx - 10.3 * k,
            cy - 7.2 * k,
            cx + 6.3 * k,
            cy + 5.0 * k,
            1.5,
            ink,
        );
        let (ex, ey) = (cx + 3.1 * k, cy + 3.0 * k);
        /* 先用餐格底色把椭圆那块铺掉：实拍里方框的两条边在椭圆内部是**断的** */
        self.fill_ellipse(
            ex.round() as i32,
            ey.round() as i32,
            (7.4 * k).round() as i32,
            (5.0 * k).round() as i32,
            bg,
            1.0,
        );
        self.pring_aa_xy_a(ex, ey, 7.4 * k, 5.0 * k, 1.5, ink, 1.0);
    }

    /* 0.6.12：原来的 `arrow_px`（"两种箭头"的 17px 预览图标）随 owner ③ 一起删掉了 ——
       二级条那两格现在画的是**端点装饰本身**（`end_shape` 的同一套几何），
       再留一份"另一种画法的箭头"只会让两处慢慢走形。 */


    /// 「长截图」那一行的图标：一竖 + 两条向下的箭头（"往下接"的意思）。
    ///
    /// 为什么不往 `ICONS` 表里加一条：那里有一条单测钉着"33 条，不许顺手再加"
    /// （图标表是参考版一比一抄的，多一条就多一处跟设计稿对不上的地方）。
    /// 这颗图标只在面板里出现一次，几笔就够，自己画更好。
    fn long_icon_px(&mut self, cx: i32, cy: i32, ink: u32) {
        let (fx, fy) = (cx as f32, cy as f32);
        /* 中间那根竖线：往上接一截，表示"画面在往下长" */
        self.pline_aa(fx, fy - 8.0, fx, fy + 2.0, 1.6, ink);
        /* 两个小箭头：一个指下、一个更下（像连续两屏） */
        self.pline_aa(fx - 4.5, fy - 1.0, fx, fy + 2.0, 1.6, ink);
        self.pline_aa(fx + 4.5, fy - 1.0, fx, fy + 2.0, 1.6, ink);
        self.pline_aa(fx - 4.5, fy + 5.0, fx, fy + 8.0, 1.6, ink);
        self.pline_aa(fx + 4.5, fy + 5.0, fx, fy + 8.0, 1.6, ink);
    }

    /// 画一个端点装饰（owner ③）：几何全在纯函数 `end_shape` 里，这里只负责落像素。
    ///
    /// 三档用的是和标注同族的**整数填充原语**（`ppoly` / `pdisc` / `pline`）——
    /// 二级条上那些 17px 的预览图标才用抗锯齿版；真正落到截图上的装饰必须跟
    /// 线身同一种"硬边"观感，混着用会看出"箭头是糊的、线是脆的"。
    fn draw_arrow_end(&mut self, tip: (i32, i32), dir: (f32, f32), w: i32, c: u32, st: EndStyle) {
        match end_shape(tip, dir, w, st) {
            None => {}
            Some(EndShape::Triangle(p)) => self.ppoly(&p, c),
            Some(EndShape::Disc(cx, cy, r)) => self.pdisc(cx, cy, r, c),
            Some(EndShape::Bar(a, b)) => self.pline(a.0, a.1, b.0, b.1, w.max(1), c),
        }
    }

    /// 调色板：21 色 7×3。选中态用 accent 描边（色块本身有颜色，填充会吃掉颜色）。
    /// 下拉位置：右对齐工具条右端、条下 8px（绘制与命中都读 `self.menu`）
    ///
    /// AM-0003：菜单从 3 行变成 5 个位置（3 动作行 + 1 分隔线 + 1 二级行），
    /// 高度 108 → 150。**所以这里必须同时加出屏翻转** —— 原来只在工具栏下方弹，
    /// 3 行时勉强不出屏，150px 在屏幕下半部分框选时必然整块跑到屏幕外，
    /// 用户看到的就是"点了 ▾ 什么都没有"（设计 §10 ③）。
    /// 菜单宽 = 左内距 34 + 最长文案 + 8 空隙 + (最宽键帽 + 10 内距) + 9 右内距，下限 190。
    ///
    /// 为什么必须量而不是写死：只有运行时的 GDI 知道"Microsoft YaHei 12px 下
    /// `复制到剪贴板` 到底几像素"。写死一个数就是在赌字体度量，而本轮的键帽
    /// `Ctrl+Shift+S` 是全表最宽的 —— 赌错就是**裁字**（用户看到"Ctrl+Shift+..."）。
    ///
    /// ⚠️ 量之前必须先把对应字号 `SelectObject` 进 `mem`：`text_metrics` 量的是**当前字体**。
    /// 量完必须把原对象选回去再 `DeleteObject`，否则后面所有文字都用错字体
    /// （症状是"整块面板字全变大/变小"，预览一眼可见，真机上很吓人）。
    fn menu_w(&mut self) -> i32 {
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        unsafe {
            /* 文案用 -12（与 `draw_menu` 一致）、键帽用 -11（AM-0004：键帽字体从 -12 收到 -11） */
            let f_lab = CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let f_key = CreateFontW(-11, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let old = SelectObject(self.mem, f_lab);
            let mut max_label = 0i32;
            for (label, _, _, _) in MENU_ITEMS.iter().chain(MENU_TAIL.iter()) {
                let u: Vec<u16> = label.encode_utf16().collect();
                max_label = max_label.max(self.text_metrics(&u).0);
            }
            SelectObject(self.mem, f_key);
            let mut max_key = 0i32;
            for (_, key, _, _) in MENU_ITEMS.iter().chain(MENU_TAIL.iter()) {
                let u: Vec<u16> = key.encode_utf16().collect();
                max_key = max_key.max(self.text_metrics(&u).0);
            }
            SelectObject(self.mem, old);
            DeleteObject(f_lab);
            DeleteObject(f_key);
            (34 + max_label + 8 + max_key + 10 + 9).max(190)
        }
    }

    fn menu_layout(&mut self) {
        /* 面板关了就把矩形清零：`over_ui` / `menu_hit` / `draw_menu` 全都以
           `menu[2] > 0` 当"这块面板存在"的判据，留着旧矩形会让鼠标在虚空里被吃掉。 */
        if !self.menu_open || !self.has_sel() {
            self.menu = [0; 4];
            self.sub = [0; 4];
            self.sub_open = None;
            self.sub_hover = None;
            return;
        }
        let [_, by, _, bh] = self.bar;
        /* AM-0004：宽**不再写死 186**。新增的 `Ctrl+Shift+S` 是全表最宽键帽，
           写死任何宽度都是"赌字体度量"（只有运行时 GDI 量得准）→ 会裁字。 */
        let w = self.menu_w();
        let h = menu_total_h();
        /* `right:0` 相对复制格（下拉贴在它右边缘） */
        let mut right = self.bar[0] + self.bar[2];
        for i in 0..self.bar_len() {
            if matches!(self.bar_item(i), BarKind::Act("copy")) {
                right = self.bar_item_x(i) + bar_w(self.bar_item(i));
            }
        }
        /* 出屏翻转：下方放不下就弹到工具栏**上方**，下限夹到 4（再夹就贴屏幕顶了）。
           判据用"下方底边超没超出屏幕"，不用"离屏幕底还有多远" ——
           后者在矮屏上会把一个明明放得下的位置也翻上去。 */
        /* 下拉挂在**二级条下沿**（没有二级条时挂主条下沿）：这一版二级条正好在
           主条下方 40px 处，写死"主条下沿 +8"会让菜单和二级条叠在一起（点不到）。 */
        let anchor_bottom = if self.subbar[2] > 0 {
            self.subbar[1] + self.subbar[3]
        } else {
            by + bh
        };
        let mut my = anchor_bottom + 8;
        if my + h > self.h {
            my = (by - h - 8).max(4);
        }
        self.menu = [(right - w).max(4), my, w, h];
        self.sub_layout();
    }

    /// 二级面板（「加到灵感板」的板列表）的几何。
    ///
    /// 默认弹在主菜单**左侧**（`x = menu.x - SUB_W - 6`，与右键菜单的二级同一手感）；
    /// 左边放不下就翻到右侧。y 与触发那一行顶部对齐，下缘超屏就上移夹住。
    fn sub_layout(&mut self) {
        let Some(row) = self.sub_open else {
            self.sub = [0; 4];
            return;
        };
        let n = self.targets.boards.len();
        if n == 0 {
            /* 没有候选就**不画面板**：这一行是置灰的，点它走的是"提示一句能照做的话"
               （PRD「不静默失败」的落点），而不是弹一块空面板。 */
            self.sub = [0; 4];
            return;
        }
        let h = sub_h(n);
        let mut x = self.menu[0] - SUB_W - 6;
        if x < 4 {
            x = self.menu[0] + self.menu[2] + 6;
        }
        /* 触发行的绝对 y：菜单行 → 位置下标 → 偏移。认不出来就不开（防御，不该发生）。 */
        let mut y = match row {
            /* 分隔线的位置下标跟着动作行数走（4 行 → 4；3 行时是 3）。正常走不到它。 */
            i if i == MENU_ITEMS.len() => self.menu[1] + menu_sep_dy(),
            _ => self.menu[1] + menu_tail_dy(), // 二级入口只有这一个
        };
        if y + h > self.h {
            y = (self.h - h - 4).max(4);
        }
        self.sub = [x, y, SUB_W, h];
    }

    /// 菜单命中。**分隔线与 1px 缝隙一律不命中**（点缝隙不该触发任何交付）。
    /// 返回 `menu_row_at` 的**位置下标**：0..2 = 三个动作行，4 = 二级入口。
    fn menu_hit(&self, x: i32, y: i32) -> Option<usize> {
        if !self.menu_open || !inside(self.menu, x, y) {
            return None;
        }
        menu_row_at(y - self.menu[1])
    }

    /// 二级面板命中（只在面板开着时有效；几何与 `sub_layout` 同源）
    fn sub_hit(&self, x: i32, y: i32) -> Option<usize> {
        if self.sub_open.is_none() || self.sub[2] <= 0 || !inside(self.sub, x, y) {
            return None;
        }
        let step = MENU_ITEM_H + MENU_GAP;
        let rel = y - self.sub[1] - 5;
        if rel < 0 {
            return None;
        }
        if rel % step >= MENU_ITEM_H {
            return None;
        }
        let i = rel / step;
        if (i as usize) < self.targets.boards.len() {
            Some(i as usize)
        } else {
            None
        }
    }

    /* ---------- 「更多」格的扩展工具面板 ----------

       纪律与主条 / 二级条 / 下拉完全一致：`more_layout` **算一次**矩形，
       绘制（`draw_more`）与命中（`more_hit`）读同一份 —— "画了但点不到"在
       结构上不可能发生。样式走 `bar_plate`（与下拉 / 菜单同一张卡），行内
       自带「图标 + 名称 + 快捷键」，所以不再叠 tooltip（二级条同款理由）。 */

    /// 面板的矩形：贴「更多」格、**右对齐那一格**；下方放不下翻到主条上方。
    ///
    /// 锚点 y 的讲究：二级条就贴在主条正下方，而面板挂在条的**右端**（「更多」格）——
    /// 二级条比面板窄（它左对齐主条）时互不相干，直接挂主条下沿；
    /// 二级条（色板）宽到盖过面板 x 区间时，锚点下沉到二级条下沿，否则面板会糊在色板上。
    fn more_layout(&mut self) {
        /* 面板关了就把矩形清零：`over_ui` / `more_hit` / `draw_more` 全都以
           `more[2] > 0` 当"这块面板存在"的判据，留旧矩形会让鼠标在虚空里被吃掉。 */
        if !self.more_open || !self.has_sel() {
            self.more = [0; 4];
            self.more_row = None;
            return;
        }
        let n = MORE_ITEMS.len() as i32;
        let h = PANEL_PAD * 2 + n * PANEL_ITEM_H;
        let w = PANEL_W.min((self.w - 8).max(60));
        let Some(i) = (0..self.bar_len())
            .find(|i| matches!(self.bar_item(*i), BarKind::Act("more")))
        else {
            self.more = [0; 4];
            return;
        };
        let right = self.bar_item_x(i) + bar_w(self.bar_item(i));
        let x = (right - w).max(4).min((self.w - w - 4).max(4));
        let anchor_bottom = if self.subbar[2] > 0 && self.subbar[0] + self.subbar[2] > x {
            self.subbar[1] + self.subbar[3]
        } else {
            self.bar[1] + self.bar[3]
        };
        let mut y = anchor_bottom + 4;
        if y + h > self.h - 4 {
            y = (self.bar[1] - 4 - h).max(4);
        }
        self.more = [x, y, w, h];
    }

    /// 面板命中：返回行下标（落在内距 / 行缝上 = None，调用方"吃掉"）。
    fn more_hit(&self, x: i32, y: i32) -> Option<usize> {
        if self.more[2] <= 0 || !inside(self.more, x, y) {
            return None;
        }
        let rel = y - self.more[1] - PANEL_PAD;
        if rel < 0 {
            return None;
        }
        let i = (rel / PANEL_ITEM_H) as usize;
        if i < MORE_ITEMS.len() {
            Some(i)
        } else {
            None
        }
    }

    /// 选中面板里第 i 行：`Tool` = `pick_tool` + 关面板；`LongShot` = 进长截图（⑤）。
    ///
    /// 用 `pick_tool` 而不是 `bar_tool_click`：面板里的工具**再点一次不回 Select** ——
    /// 它们不在主条上，没有"再点一次回到选框"的入口语义；回到 Select 仍走
    /// 「再点一次主条上已选中的工具格」那条老路。
    fn more_apply(&mut self, i: usize) {
        let Some(item) = MORE_ITEMS.get(i).copied() else {
            return;
        };
        self.more_open = false;
        self.more_row = None;
        match item {
            MoreItem::Tool(t) => self.pick_tool(t),
            /* 长截图不是工具：它不改 `self.tool`（画标注的能力原样保留），
               只把整场会话的"滚轮语义"换掉。面板先收起，`enter_long` 自己会重绘。 */
            MoreItem::LongShot => self.enter_long(),
        }
    }

    /// 画面板：卡片底 + 每行「图标 + 名称 + 快捷键」（当前工具行用强调色标出）。
    fn draw_more(&mut self) {
        if !self.more_open || !self.has_sel() || self.more[2] <= 0 {
            return;
        }
        let [x, y, w, _h] = self.more;
        self.bar_plate(x, y, w, PANEL_PAD * 2 + MORE_ITEMS.len() as i32 * PANEL_ITEM_H, 8);
        let pal = self.pal;
        for (i, item) in MORE_ITEMS.iter().enumerate() {
            let iy = y + PANEL_PAD + i as i32 * PANEL_ITEM_H;
            /* 高亮的判据：`Tool` 行看当前工具，`LongShot` 行看**模式开没开** ——
               两类的"选中"是两种状态，混用 `self.tool` 会让长截图那一行永远不高亮。 */
            let active = match item {
                MoreItem::Tool(t) => self.tool == *t,
                MoreItem::LongShot => self.long_on,
            };
            if Some(i) == self.more_row {
                self.pfill_round(x + 4, iy, x + w - 4, iy + PANEL_ITEM_H, 6, pal.hover);
            }
            /* 图标与主条同一套（`icon_px` 直映 ICONS），20px 居中 —— 换一套画风
               就成了"另一个软件"（owner 的口径）。
               `LongShot` 不是 `Tool`，没有 ICONS 里的条目，走自己的 `long_icon_px`
               （ICONS 表有单测钉着"33 条，不许顺手再加"）。 */
            let (label, key) = match item {
                MoreItem::Tool(t) => {
                    let ink = if active { pal.accent } else { pal.icon };
                    self.icon_px(x + 22, iy + PANEL_ITEM_H / 2, *t, ink);
                    tool_label(*t)
                }
                MoreItem::LongShot => {
                    let ink = if active { pal.accent } else { pal.icon };
                    self.long_icon_px(x + 22, iy + PANEL_ITEM_H / 2, ink);
                    ("长截图", "滚轮")
                }
            };
            let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
            let lab: Vec<u16> = label.encode_utf16().collect();
            let key_s: Vec<u16> = key.encode_utf16().collect();
            unsafe {
                let f = CreateFontW(-13, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
                let oldf = SelectObject(self.mem, f);
                SetBkMode(self.mem, TRANSPARENT);
                SetTextColor(self.mem, rgb(if active { pal.accent } else { pal.icon }));
                let mut rc = RectPos {
                    left: x + 40,
                    top: iy,
                    right: x + w - 34,
                    bottom: iy + PANEL_ITEM_H,
                };
                DrawTextW(self.mem, lab.as_ptr(), lab.len() as i32, &mut rc, 0x20 | 0x4);
                SetTextColor(self.mem, rgb(pal.text2));
                let mut krc = RectPos {
                    left: x + w - 30,
                    top: iy,
                    right: x + w - 10,
                    bottom: iy + PANEL_ITEM_H,
                };
                DrawTextW(self.mem, key_s.as_ptr(), key_s.len() as i32, &mut krc, 0x20 | 0x4);
                SelectObject(self.mem, oldf);
                DeleteObject(f);
            }
        }
        self.solidify(self.more);
    }

    fn draw_menu(&mut self) {
        if !self.menu_open || !self.has_sel() || self.menu[2] <= 0 {
            return;
        }
        let [x, y, w, h] = self.menu;
        self.bar_plate(x, y, w, h, 12);
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        /* AM-0004 的四处版式修正（其余行为与文案**逐字不变**）：
           ① 键帽字体 -12 → **-11**、胶囊高 14 → **16**（`iy+8 … iy+24`，圆角 4 不变）；
           ② **量键帽宽必须在选中 -11 字体之后**（否则量到的是 -12 的宽，胶囊会偏宽）；
           ③ 文案框右界**跟着 `kx` 走**（`right: kx - 8`），不再写死 `x+w-56` ——
              键帽字体一收窄 `kx` 就右移，写死的话最长那行会和键帽重叠；
           ④ 菜单图标 16 → **15**（与键帽同档，线宽 1.5 下才不挤）。
           两个字体在循环外各建一次，循环里只 `SelectObject` 切换 —— 免得每帧建 8 个 GDI 对象。 */
        unsafe {
            let f_lab = CreateFontW(-12, 0, 0, 0, 400, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let f_key = CreateFontW(-11, 0, 0, 0, 400, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f_lab);
            SetBkMode(self.mem, TRANSPARENT);

            /* 四行动作 + 尾部那行共用同一套画法：`(文案, 键帽, 图标, 墨色, 位置下标)` */
            let rows: [(&str, &str, &str, u32, usize); 6] = [
                (
                    MENU_ITEMS[0].0,
                    MENU_ITEMS[0].1,
                    MENU_ITEMS[0].3,
                    self.pal.icon,
                    0,
                ),
                (
                    MENU_ITEMS[1].0,
                    MENU_ITEMS[1].1,
                    MENU_ITEMS[1].3,
                    self.pal.icon,
                    1,
                ),
                (
                    MENU_ITEMS[2].0,
                    MENU_ITEMS[2].1,
                    MENU_ITEMS[2].3,
                    self.pal.icon,
                    2,
                ),
                (
                    MENU_ITEMS[3].0,
                    MENU_ITEMS[3].1,
                    MENU_ITEMS[3].3,
                    self.pal.icon,
                    3,
                ),
                /* 尾部行（位置下标 = len+1）：候选为空时置灰，但**行本身照画** ——
                   看得见才知道有这个功能（坑 #97：看不见的入口等于没有）。 */
                (
                    MENU_TAIL[0].0,
                    MENU_TAIL[0].1,
                    MENU_TAIL[0].3,
                    if self.targets.boards.is_empty() {
                        self.pal.text3
                    } else {
                        self.pal.icon
                    },
                    MENU_ITEMS.len() + 1,
                ),
                ("", "", "", 0, usize::MAX), // 分隔线占位（不画文字）
            ];
            let empty = self.targets.boards.is_empty();
            for (label, key, icon, ink, row) in rows {
                if row == usize::MAX {
                    /* 分隔线：AM-0004 内缩 9 → **12**（面板更宽了，线要跟着收） */
                    let sy = y + menu_sep_dy();
                    self.pfill(
                        x + 12,
                        sy + MENU_SEP_H / 2,
                        x + w - 12,
                        sy + MENU_SEP_H / 2,
                        self.pal.edge,
                    );
                    continue;
                }
                let iy = if row == MENU_ITEMS.len() + 1 {
                    y + menu_tail_dy()
                } else {
                    y + menu_item_dy(row)
                };
                let tail = row == MENU_ITEMS.len() + 1;
                /* 悬停底：和托盘条目同一套（居中、圆角、`pal.hover`）。
                   尾部行在候选为空时不亮（它是"不可交付"的那一态）。 */
                if self.menu_hover == Some(row) && !(tail && empty) {
                    self.pfill_round(x + 5, iy, x + w - 5, iy + MENU_ITEM_H, 8, self.pal.hover);
                }
                self.draw_icon(
                    x as f32 + 17.0,
                    iy as f32 + MENU_ITEM_H as f32 / 2.0,
                    15.0,
                    icon,
                    ink,
                );
                /* ① 键帽宽（**在 -11 字体下量**）→ 算 `kx` → 胶囊 → 键帽字 */
                SelectObject(self.mem, f_key);
                let ks: Vec<u16> = key.encode_utf16().collect();
                let (kw, _) = self.text_metrics(&ks);
                let kx = x + w - 9 - (kw + 10);
                self.pfill_round(kx, iy + 8, kx + kw + 10, iy + 24, 4, self.pal.key_bg);
                SetTextColor(self.mem, rgb(self.pal.text3));
                let mut rk = RectPos {
                    left: kx + 5,
                    top: iy + 8,
                    right: kx + kw + 5,
                    bottom: iy + 24,
                };
                DrawTextW(self.mem, ks.as_ptr(), ks.len() as i32, &mut rk, 0x20 | 0x4);
                /* ③ 文案框右界 = kx - 8（结构性保证"文案不压键帽"） */
                SelectObject(self.mem, f_lab);
                let ls: Vec<u16> = label.encode_utf16().collect();
                SetTextColor(self.mem, rgb(ink));
                let mut rc = RectPos {
                    left: x + 34,
                    top: iy,
                    right: kx - 8,
                    bottom: iy + MENU_ITEM_H,
                };
                /* 0x20 = DT_SINGLELINE，0x4 = DT_VCENTER */
                DrawTextW(self.mem, ls.as_ptr(), ls.len() as i32, &mut rc, 0x20 | 0x4);
                /* 尾部行右侧的「会展开二级」小箭头（与右键菜单 ChevronRight 同语义） */
                if tail {
                    self.draw_icon(
                        (x + w - 22) as f32,
                        iy as f32 + MENU_ITEM_H as f32 / 2.0,
                        15.0,
                        "chevronRight",
                        self.pal.text3,
                    );
                }
            }
            SelectObject(self.mem, oldf);
            DeleteObject(f_lab);
            DeleteObject(f_key);
        }
        self.solidify([x, y, w, h]);
    }

    /// 「加到灵感板」的二级面板：板名列表。
    ///
    /// 板名可能是任意长度的标签名 → 超宽一律 `DT_END_ELLIPSIS`（0x8000）截断，
    /// 不然长名字会把键帽区推出面板外（看起来就是"渲染坏了"）。
    fn draw_sub(&mut self) {
        if self.sub_open.is_none() || self.sub[2] <= 0 {
            return;
        }
        let [x, y, w, h] = self.sub;
        /* AM-0004：圆角 10 → 12（与主菜单同族；二级是"同一张卡片的下一层"） */
        self.bar_plate(x, y, w, h, 12);
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        /* 0x8000 = DT_END_ELLIPSIS，0x20 = DT_SINGLELINE，0x4 = DT_VCENTER */
        const DT_TAIL: u32 = 0x8000 | 0x20 | 0x4;
        let items: Vec<SnipTarget> = self.targets.boards.clone();
        for (i, t) in items.iter().enumerate() {
            let iy = y + sub_row_dy(i);
            if self.sub_hover == Some(i) {
                self.pfill_round(x + 5, iy, x + w - 5, iy + MENU_ITEM_H, 8, self.pal.hover);
            }
            self.draw_icon(
                x as f32 + 17.0,
                iy as f32 + MENU_ITEM_H as f32 / 2.0,
                16.0,
                "board",
                self.pal.icon,
            );
            unsafe {
                let f = CreateFontW(-12, 0, 0, 0, 400, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
                let oldf = SelectObject(self.mem, f);
                SetBkMode(self.mem, TRANSPARENT);
                SetTextColor(self.mem, rgb(self.pal.icon));
                let ls: Vec<u16> = t.label.encode_utf16().collect();
                let mut rc = RectPos {
                    left: x + 34,
                    top: iy,
                    right: x + w - 12,
                    bottom: iy + MENU_ITEM_H,
                };
                DrawTextW(self.mem, ls.as_ptr(), ls.len() as i32, &mut rc, DT_TAIL);
                SelectObject(self.mem, oldf);
                DeleteObject(f);
            }
        }
        self.solidify([x, y, w, h]);
    }

    /// 一块浮层底（菜单与提示面板共用）：柔影 → 1px 外沿 → 1px 内描边 → 底。
    /// 四层的必要性见 `Palette` 上面那段：只画其中一层，总有一类背景会糊掉；
    /// 深浅两版的"外沿/内描边"角色正好互换，所以顺序不变、只换色。
    /// 把一块矩形内的不透明像素的 alpha 压成 255。
    ///
    /// **为什么必须有这一步**：GDI 的 `DrawTextW` 只写 RGB，不动 32bpp DIB 的第 4 个字节；
    /// 而覆盖层是用 `UpdateLayeredWindow(ULW_ALPHA)` 上屏的 —— alpha=0 的字在真机上
    /// 直接透出桌面，看起来就是"字发虚 / 缺笔画 / 只显示一半"。
    /// 离屏预览是存 BMP（忽略 alpha），所以预览永远正常，这个 bug 只能在真机上看到，
    /// 之前几轮"字体看不清"的误判都是它。
    fn solidify(&mut self, r: [i32; 4]) {
        let (x0, y0) = (r[0].max(0), r[1].max(0));
        let (x1, y1) = ((r[0] + r[2]).min(self.w), (r[1] + r[3]).min(self.h));
        let row = self.w as usize * 4;
        for y in y0..y1 {
            let base = y as usize * row;
            for x in x0..x1 {
                unsafe { *self.bits.add(base + x as usize * 4 + 3) = 255 };
            }
        }
    }

    fn bar_plate(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32) {
        let (x1, y1) = (x + w, y + h);
        /* AM-0004：柔影 **3 层 → 2 层**，α 从 `0.09/k` 改成显式两档 `[0.30, 0.28]`
           （PRD：`0 4px 14px 30%` + `0 1px 3px 28%`）。
           ⚠️ 这两档比原来的 0.09/0.045 重三倍多。它混的是**底图 RGB**（`put()` 不写 alpha，
           见设计 §1.C），不会让面板变透明，但卡片投在截图上的影子会明显变重。
           真机若觉得脏，回落顺序：`0.30/0.28` → **`0.18/0.12`**（只改这一处两个数）。 */
        for (k, a) in [(1i32, 0.30f32), (2, 0.28)] {
            self.pfill_round_a(x - k, y - k + 2, x1 + k, y1 + k + 2, r + k, 0x000000, a);
        }
        self.pfill_round(x - 1, y - 1, x1 + 1, y1 + 1, r + 1, self.pal.edge_out);
        self.pfill_round(x, y, x1, y1, r, self.pal.edge);
        self.pfill_round(x + 1, y + 1, x1 - 1, y1 - 1, (r - 1).max(1), self.pal.bg);
    }

    /// 一个格子的底：选中 / 悬停 / **按下**（三态）。
    ///
    /// 只给离屏预览（`bar_preview` 的"四态并排"那张图）用 —— 主条与二级条的真实
    /// 绘制各自内联了这套逻辑（它们的格高、圆角、选中态都不一样，抽出来反而更难读），
    /// 所以这里加 `cfg(test)`，免得在正式构建里留一个"永远没人调"的方法。
    ///
    /// `press` **优先于 `hover`**：按下去时不该还显示悬停底 —— 否则两态同色，
    /// 用户分不出"我按下去了没有"，AC-07 也无从判。
    #[cfg(test)]
    fn bar_btn(
        &mut self,
        ix: i32,
        y: i32,
        iw: i32,
        h: i32,
        active: bool,
        hover: bool,
        press: bool,
    ) {
        /* 高亮是**居中 36px**（设计稿 §6.1），不是"贴着条上下各 3px"：
           条高 56 时后者会拉成一条 50px 的大色块，看着像整格被选中。
           条高 48 后 `36.min(48-8)=36`，公式不变、结果不变。 */
        let bh = 36.min(h - 8).max(24);
        let y0 = y + (h - bh) / 2;
        let (x0, x1, y1) = (ix + 2, ix + iw - 2, y0 + bh);
        if active {
            /* 原型 `.tool.is-active`：accent 16% 底 + 34% 1px 内环 + accent 墨色，
               不是"实心蓝块"。实心蓝只属于分裂按钮。 */
            self.pfill_round_a(x0, y0, x1, y1, BTN_RADIUS, self.pal.accent, 0.16);
            self.pstroke_round_a(x0, y0, x1, y1, BTN_RADIUS, self.pal.accent, 0.34);
        } else if press {
            self.pfill_round(x0, y0, x1, y1, BTN_RADIUS, self.pal.press);
        } else if hover {
            self.pfill_round(x0, y0, x1, y1, BTN_RADIUS, self.pal.hover);
        }
    }

    /// 12 个工具图标 —— 24px 网格、**图标框 22、线宽 1.8**、全部抗锯齿。
    ///
    /// 造型是 0.3.x 甲方认可的那一套（第一版 ±9px 硬像素"画得太丑"后重画的），
    /// 这一版只把图标框从 20 提到 22、线宽从 1.5 提到 1.8 —— 所以下面这些坐标
    /// 是**原值等比放大 1.1 后的结果**，不是重新设计。别按"看着更顺眼"再改形状。
    /// 画一个参考版图标：`size` 是渲染边长（viewBox 24 等比缩放）。
    ///
    /// AM-0004 的两处改动（其余一字未动）：
    /// ① 线宽 `w = 1.6 * s` → `stroke_px(size)`：**全屏唯一 1.5px**（旧口径一屏三种粗细）；
    /// ② mode 0 的逐段循环 → `ppolyline_aa`：**整条折线只混一次**，折点不再比直段更实。
    /// 虚线节距（`1.6 * s` / `3.2 * s`）**故意不动** —— 少改一处就少一个回归面。
    fn draw_icon(&mut self, cx: f32, cy: f32, size: f32, name: &str, ink: u32) {
        let parts = icon_parts(name);
        if parts.is_empty() {
            return;
        }
        let s = size / 24.0;
        let ox = cx - size * 0.5;
        let oy = cy - size * 0.5;
        let w = stroke_px(size);
        for (mode, alpha, d) in parts {
            let polys = svg_polys(d);
            for poly in &polys {
                if poly.len() < 2 {
                    continue;
                }
                let pts: Vec<(f32, f32)> = poly
                    .iter()
                    .map(|(x, y)| (ox + x * s, oy + y * s))
                    .collect();
                match mode {
                    1 => self.ppoly_aa_a(&pts, ink, *alpha),
                    2 => self.pstroke_dashed(&pts, w, ink, 1.6 * s, 3.2 * s),
                    _ => self.ppolyline_aa(&pts, w, ink, *alpha),
                }
            }
        }
    }

    /// 工具图标 —— 直接映射到参考版的 icon id（`screenshot-toolbar-v2` §附录 A）
    fn icon_px(&mut self, cx: i32, cy: i32, t: Tool, ink: u32) {
        let name = match t {
            Tool::Select => "select",
            Tool::Rect => "rect",
            Tool::Ellipse => "ellipse",
            Tool::Line => "line",
            Tool::Arrow => "arrow",
            Tool::Pen => "pen",
            Tool::Marker => "marker",
            Tool::Mosaic => "mosaic",
            Tool::Blur => "blur",
            Tool::Text => "text",
            Tool::Number => "badge",
            /* 橡皮擦这一版**必须**是可达的（实拍主条第 7 格），所以补了专门的图标：
               一块斜放的橡皮 + 一条分界线（借 `cross` 会跟"叉号图章"撞脸）。 */
            Tool::Eraser => "eraser",
            Tool::Callout => "callout",
            Tool::Block => "block",
            Tool::Sticker => "sticker",
            Tool::Check => "check",
            Tool::Cross => "cross",
            Tool::Image => "image",
        };
        self.draw_icon(cx as f32, cy as f32, 20.0, name, ink);
    }

    /// 6 个动作图标（同一套线宽 1.8 与抗锯齿，别跟工具图标两种画风）
    /// 动作图标 —— 同样走参考版的图标表
    fn act_px(&mut self, cx: i32, cy: i32, a: &str, ink: u32) {
        let name = match a {
            "undo" => "undo",
            "redo" => "redo",
            "cancel" => "close",
            "pin" => "pin",
            "save" => "save",
            "copy" => "copy",
            "more" => "more",
            "longdone" => "check",
            "ocr" => "ocr",
            "share" => "share",
            _ => "copy",
        };
        self.draw_icon(cx as f32, cy as f32, 20.0, name, ink);
    }

    /// 量一段文字的像素宽高（`DT_CALCRECT`）。中文只能靠 GDI 量 ——
    /// 像素直绘算不出字形宽度，气泡和快捷键面板的排版全靠这个。
    /// 前提：调用前已经把要用的字体选进 `mem`。
    fn text_metrics(&self, s: &[u16]) -> (i32, i32) {
        let mut rc = RectPos::default();
        unsafe {
            DrawTextW(self.mem, s.as_ptr(), s.len() as i32, &mut rc, DT_CALCRECT | DT_SINGLELINE);
        }
        ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
    }

    /// 悬停气泡。主条与展开面板共用：`cx` 是目标按钮中心，`bottom` 是气泡要贴住的底边
    /// （主条/面板的顶边 —— 气泡永远画在它上面）。
    ///
    /// 两段两色：功能名用图标墨色、快捷键用第二级灰（设计稿 §01 的 tip）——
    /// 于是宽带要分两次量、分两次画，不能像以前拼成一个字符串。
    fn draw_tip(&mut self, k: BarKind, cx: i32, bottom: i32) {
        let (mut label, mut key) = bar_label(k);
        /* 形状格 / 马赛克格在气泡里报当前形态 —— 它们的图标会随状态变，
           不写出来用户不知道现在到底是矩形还是椭圆、是马赛克还是模糊。 */
        match k {
            BarKind::Tool(Tool::Rect) => {
                label = if self.shape == Tool::Ellipse {
                    "椭圆"
                } else {
                    "矩形"
                };
                key = "二级条可切形状";
            }
            BarKind::Tool(Tool::Mosaic) => {
                label = if self.mosaic_blur {
                    "高斯模糊"
                } else {
                    "马赛克"
                };
                key = "二级条可切形态";
            }
            BarKind::Act("copy") => {
                key = if self.more_hover {
                    "点右侧 ▾ 更多输出"
                } else {
                    "Ctrl+C"
                };
            }
            _ => {}
        }
        if label.is_empty() {
            return;
        }
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        let lab: Vec<u16> = label.encode_utf16().collect();
        let key_s: Vec<u16> = key.encode_utf16().collect();
        let pal = self.pal;
        unsafe {
            /* -18 而不是 -16：owner 2026-11-18 说"气泡字看不清"。这台机器是 2560×1600 +
               125% 缩放，16px 物理字只相当于 12.8px 逻辑字，比系统正文小一档。 */
            let f = CreateFontW(-18, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f);
            SetBkMode(self.mem, TRANSPARENT);
            let (lab_w, th) = self.text_metrics(&lab);
            let (key_w, _) = self.text_metrics(&key_s);
            let gap = if key.is_empty() { 0 } else { 12 };
            let inner = lab_w + gap + key_w;
            let bx = (cx - inner / 2 - 8).max(4).min((self.w - inner - 20).max(4));
            let byy = (bottom - th - 20).max(4);
            /* 气泡的边界比工具栏面板再厚一档（外沿 + 内描边），因为它经常直接压在
               杂乱的截图内容上：浅色主题里只画一条 #e2e2dd 的淡边，白底上一融就"看不清"了。 */
            self.pfill_round(bx - 2, byy - 2, bx + inner + 18, byy + th + 12, 7, pal.edge_out);
            self.pfill_round(bx - 1, byy - 1, bx + inner + 17, byy + th + 11, 6, pal.edge);
            self.pfill_round(bx, byy, bx + inner + 16, byy + th + 10, 5, pal.bg);
            SetTextColor(self.mem, rgb(pal.icon));
            let mut trc = RectPos {
                left: bx + 8,
                top: byy + 5,
                right: bx + 8 + lab_w,
                bottom: byy + th + 5,
            };
            DrawTextW(self.mem, lab.as_ptr(), lab.len() as i32, &mut trc, DT_SINGLELINE);
            if !key.is_empty() {
                SetTextColor(self.mem, rgb(pal.text2));
                let mut krc = RectPos {
                    left: bx + 8 + lab_w + gap,
                    top: byy + 5,
                    right: bx + 8 + inner,
                    bottom: byy + th + 5,
                };
                DrawTextW(self.mem, key_s.as_ptr(), key_s.len() as i32, &mut krc, DT_SINGLELINE);
            }
            SelectObject(self.mem, oldf);
            DeleteObject(f);
            self.solidify([bx - 2, byy - 2, inner + 20, th + 14]);
        }
    }

    /// 气泡：主条上悬停的那一项（二级条这一版不做气泡 —— 它每格都有图标，
    /// 再叠一层气泡会压住主条本身；必要的数值已经在 `draw_notice` 里报过）。
    fn draw_bar_tip(&mut self) {
        if let Some(i) = self.hover {
            let cx = self.bar_item_x(i) + bar_w(self.bar_item(i)) / 2;
            /* 二级条在下方时，气泡贴**主条上沿**，否则会被二级条顶掉 */
            self.draw_tip(self.bar_item(i), cx, self.bar[1]);
        }
    }

    fn draw_sel(&mut self) {
        /* 其它已确认的块：1px 细蓝框（无把手）—— 多框选时每一块都看得见（0.4.24） */
        let act = self.sel;
        for i in 0..self.areas.len() {
            let r = self.areas[i];
            if Some(r) == act || r[2] <= 0 || r[3] <= 0 {
                continue;
            }
            /* AM-0004：原来硬编码 `0x6C3FD1`，后来改走 `pal.accent`（两套主题各色）；
               0.6.15 起统一走 `SEL_PURPLE` —— 浅色主题的 accent 是蓝的，
               owner 要的是"软件的紫色"，见常量注释。 */
            self.pframe(r[0], r[1], r[0] + r[2], r[1] + r[3], 1, SEL_PURPLE);
        }
        let Some([x, y, w, h]) = self.sel else { return };
        if w <= 0 || h <= 0 {
            return;
        }
        // 2px 蓝框 + **八个**把手（像素直绘，理由同上：GDI 画笔在这块 DIB 上不可靠）
        self.pframe(x, y, x + w, y + h, 2, SEL_PURPLE);
        /* 把手 = **四角 + 四边中点**（owner 给了参考图：八个）。
           0.6.x 只画了四个角，而 `handle_hit` 从 0.6.11 起就支持八个方向 ——
           于是"拖得动的地方"和"看得见的地方"不一致：边中点是隐形热区，
           用户只能靠试。这里把绘制补齐，让两者对上。

           边中点只在**画得下**时才画（`SEL_HANDLE_MIN_SIDE`，见常量的推导）：
           窄条的八个 9×9 方块会连成一条紫带，"八个把手"反而看不出来。
           角把手始终画 —— 它是"这块存在"的唯一锚点，8×8 时也得看得见。 */
        let (mx, my) = (x + w / 2, y + h / 2);
        let mut handles = [(0i32, 0i32); 8];
        let mut n = 0;
        /* 角（0..3）与 `handle_hit` 的顺序一致：左上 / 右上 / 左下 / 右下 */
        for p in [(x, y), (x + w, y), (x, y + h), (x + w, y + h)] {
            handles[n] = p;
            n += 1;
        }
        /* ⚠️ 门槛判的是**分开这两个把手的那条边**，不是本人所在的那条边：
           上/下中点之间隔着**宽**，所以 `w` 够才画；左/右中点之间隔着**高**，所以 `h` 够才画。
           写成"上中点看 h、左中点看 w"（按各自所在的边判）会正好反掉 ——
           10×40 的窄条会画出上下中点（挤在 10px 宽里连成紫带）却不画左右中点。
           `sel_handles_skip_edge_mid_on_narrow_strip` 就是钉这一条的。 */
        if w >= SEL_HANDLE_MIN_SIDE {
            handles[n] = (mx, y);
            n += 1;
            handles[n] = (mx, y + h);
            n += 1;
        }
        if h >= SEL_HANDLE_MIN_SIDE {
            handles[n] = (x, my);
            n += 1;
            handles[n] = (x + w, my);
            n += 1;
        }
        for &(cx, cy) in &handles[..n] {
            /* **白圈在外、紫色实心在内**（参考图；0.6.x 是白底 + 1px 边，正好反着）。
               ⚠️ 白圈**必须留在外面**，两条理由：
               ① 把手压在**任意**截图内容上。只有白（`0xFFFFFF`）在任何明暗背景上
                  都能拉开边界；纯紫压在深色照片/深色代码上就糊没了。
               ② 反着做（紫在外、白在内）在浅色/白底内容上会变成一圈白 ——
                  内白和外白连成一片，把手彻底看不见。外圈才是"边界"，
                  它必须是与内容最容易区分的那一色。
               内圈用 `SEL_PURPLE`（不是 `pal.accent`）：见常量注释，浅色主题的
               accent 是蓝的，而 owner 要的是软件的紫。 */
            self.pfill(cx - 4, cy - 4, cx + 5, cy + 5, 0xFFFFFF);
            self.pfill(cx - 3, cy - 3, cx + 4, cy + 4, SEL_PURPLE);
        }
        // 尺寸标签（文字只能是 GDI：中文/字形没法自己点像素）
        /* v2 的 HUD：宽高 + 屏幕坐标（等宽数字靠字体本身；缩放比拿不到——
           覆盖层全程物理像素，DPI 只在 main.rs 那边有）。 */
        let blocks = self.areas.len() + usize::from(!self.areas.contains(&[x, y, w, h]));
        /* AM-0004：**两级文字**（设计 §4.11 的 ①–⑥ 六步）。
           以前是"单行把四件事塞在一起、直角、硬编码黑底白字" ——
           浅色主题下就是黑块白字压在浅色截图内容上（P5）。
           现在：主行「1024 × 768」（15px/600 `pal.icon`）+ 次行「x 320  y 140」
           （12px/400 `pal.text2`），底走 `pal.bg`、1px `pal.edge` 描边、圆角 6。
           信息一条不丢：块数只在 blocks>1 时追加到**次行**（降级，不删除）。 */
        /* ★ **HUD 说的是"要交付的东西"**（0.6.18，owner：这个要跟着长截图一起变）：
           长截图拼起来之后，交付 / 贴图 / 保存的是那张长图，不是屏幕上这个 775px 高的框。
           原来这里恒显示选区尺寸 —— 用户滚了几千像素，右下角还写着 907 × 775，
           完全看不出拼到哪了。现在长图存在时主行换成「宽 × 长图高」，次行加「长图」
           标注；**框本身一个像素都不动**，换的只是标签的口径。 */
        let ls = self.long_shot.as_ref().filter(|l| l.w > 0 && l.h > 0);
        let (dw, dh) = match ls {
            Some(l) => (l.w, l.h),
            None => (w, h),
        };
        let main_line = format!("{} × {}", dw, dh);
        let mut sub_line = format!("x {}  y {}", self.ox + x, self.oy + y);
        if ls.is_some() {
            sub_line.push_str(" · 长图");
        }
        /* 撞上限：HUD 是**一定会重绘**的那一处（真机上它显示 900×4991 从来没丢过），
           所以这句放在这里最保险 —— 横幅那条路被证实"画了不显示"（pitfalls 136）。 */
        if self.long_capped {
            sub_line.push_str(" · 已到上限");
        }
        /* 多框选时把块数写进 HUD：不然用户不知道自己已经加了几块、
           也不知道交付时会被怎么拼起来（owner 2026-11-21 要的"多次加入再合并"）。
           ⑥ 起方向由 `Tab` 切，所以这里读当前方向而不是写死"纵向"。 */
        if blocks > 1 {
            sub_line.push_str(&format!(
                " · 共 {} 块 · {}",
                blocks,
                self.stack_dir.label()
            ));
        }
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        let main_u: Vec<u16> = main_line.encode_utf16().collect();
        let sub_u: Vec<u16> = sub_line.encode_utf16().collect();
        unsafe {
            /* ① 先量：主行 -15/600、次行 -12/400（`text_metrics` 量的是**当前字体**） */
            let f_main = CreateFontW(-15, 0, 0, 0, 600, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let f_sub = CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f_main);
            SetBkMode(self.mem, TRANSPARENT);
            let (mw, mh) = self.text_metrics(&main_u);
            SelectObject(self.mem, f_sub);
            let (sw, sh) = self.text_metrics(&sub_u);
            /* ③ inner = max(两行宽)；高 = 主行 + 2 行间 + 次行 */
            let inner_w = mw.max(sw);
            let inner_h = mh + 2 + sh;
            let bw = 8 * 2 + inner_w;
            let bh = 4 * 2 + inner_h;
            /* ④ 位置：沿用现状三分支（不改成 6px，少一个观感变量） */
            let lx = x;
            let bar_above = self.has_sel() && self.bar[1] + self.bar[3] <= y + 1;
            let ly = if bar_above {
                y + 6
            } else if y > bh + 12 {
                y - bh - 8
            } else {
                y + 4
            };
            /* ⑤ 画：先画大一圈的 `edge` 当 1px 描边（差集思路），再画底 */
            self.pfill_round(lx - 1, ly - 1, lx + bw + 1, ly + bh + 1, 7, self.pal.edge);
            self.pfill_round(lx, ly, lx + bw, ly + bh, 6, self.pal.bg);
            SelectObject(self.mem, f_main);
            SetTextColor(self.mem, rgb(self.pal.icon));
            let mut rc = RectPos {
                left: lx + 8,
                top: ly + 4,
                right: lx + bw - 8,
                bottom: ly + 4 + mh,
            };
            DrawTextW(self.mem, main_u.as_ptr(), main_u.len() as i32, &mut rc, DT_SINGLELINE);
            SelectObject(self.mem, f_sub);
            SetTextColor(self.mem, rgb(self.pal.text2));
            let mut rc2 = RectPos {
                left: lx + 8,
                top: ly + 4 + mh + 2,
                right: lx + bw - 8,
                bottom: ly + bh - 4,
            };
            DrawTextW(self.mem, sub_u.as_ptr(), sub_u.len() as i32, &mut rc2, DT_SINGLELINE);
            SelectObject(self.mem, oldf);
            DeleteObject(f_main);
            DeleteObject(f_sub);
            /* ⑥ solidify 必须**含那 1px 描边**：少这一圈，真机上标签左/上会出现一条
               透底细线；而离屏 BMP 忽略 alpha，预览永远看不出来（设计 §1.C）。 */
            self.solidify([lx - 1, ly - 1, bw + 2, bh + 2]);
        }
    }

    /* ---------------- 未选区态提示（AM-0004 本轮唯一的新元素） ----------------

       F1 之后、拖框之前，屏幕**顶部居中**一块卡片，告诉第一次用的人现在该干什么。
       **纯提示、不可点**：它不参与任何命中（`on_mouse` 一个字不改），点它没有任何反应。

       为什么放顶部：底部是工具栏（有选区时）与快捷键面板（右下），顶部只有 `notice`
       在 y=18 那一条 —— 两者**同槽互斥**（见 `hint_layout` 的早退）。

       为什么只有 2 个接线点（`render()` 各一行 + `over_ui()` 一项）：提示不可点，
       就不需要碰 `on_mouse` 那条最热的路径（设计 §1.A 的落点 ③⑤ 因此都不用做）。 */

    /// 量出提示条矩形。**必须在 `render()` 的布局段调用**（`fill_base` 之前）：
    /// `over_ui` 在绘制段被 `loupe_rect` / `hover_window` 读，放晚了会有一帧
    /// "放大镜压在提示条上"。
    fn hint_layout(&mut self) {
        self.hint = [0; 4];
        /* 有选区时它必须消失（拖框一起手就没了） */
        if self.has_sel() {
            return;
        }
        /* 顶部只有一块地：`notice` 优先（它是在报"刚才那下失败了"，比提示重要）。
           两者同槽互斥 —— 这就是 AC-11 ③ 的实现方式。 */
        if self.notice.is_some() {
            return;
        }
        let tip = "拖拽框选 · 单击取窗口";
        let lead = "全屏";
        let tail = "退出";
        let cap_a = "Ctrl+A";
        let cap_esc = "Esc";
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        unsafe {
            let f = CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f);
            SetBkMode(self.mem, TRANSPARENT);
            /* 键帽宽与 `draw_keys` 同一套公式（+8 内距、最小 18）—— 同一块屏幕上
               出现两种键帽是"外挂感"的来源。 */
            let cap_w = |c: &mut Ctx, s: &str| {
                let u: Vec<u16> = s.encode_utf16().collect();
                (c.text_metrics(&u).0 + 8).max(18)
            };
            let mut w = 14 + 16 + 8; // 左内距 + 图标 + 图标与文字间距
            let tu: Vec<u16> = tip.encode_utf16().collect();
            w += self.text_metrics(&tu).0 + 16;
            w += cap_w(self, cap_a) + 4;
            let lu: Vec<u16> = lead.encode_utf16().collect();
            w += self.text_metrics(&lu).0 + 10;
            w += cap_w(self, cap_esc) + 4;
            let xu: Vec<u16> = tail.encode_utf16().collect();
            w += self.text_metrics(&xu).0 + 14;
            SelectObject(self.mem, oldf);
            DeleteObject(f);
            let h = 42;
            let x = ((self.w - w) / 2).clamp(4, (self.w - w - 4).max(4));
            self.hint = [x, 18, w, h];
        }
    }

    /// 画提示条。**字是 GDI 写的，所以最后必须 `solidify` 含描边那一圈** ——
    /// 漏了就是真机透底，而离屏 BMP 看不出来（AC-11 的 `auto` 那一条就是钉这个）。
    fn draw_hint(&mut self) {
        if self.hint[2] <= 0 {
            return;
        }
        let [x, y, w, h] = self.hint;
        let pal = self.pal;
        /* 先画大一圈的 `edge` 当 1px 描边，再画底（与 `draw_notice` 同一套差集思路） */
        self.pfill_round(x - 1, y - 1, x + w + 1, y + h + 1, 13, pal.edge);
        self.pfill_round(x, y, x + w, y + h, 12, pal.bg);
        /* 紫强调小图标：它是"现在该干什么"的视觉锚点 */
        self.draw_icon(
            (x + 14 + 8) as f32,
            (y + h / 2) as f32,
            16.0,
            "select",
            pal.accent,
        );
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        let tip: Vec<u16> = "拖拽框选 · 单击取窗口".encode_utf16().collect();
        unsafe {
            let f = CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f);
            SetBkMode(self.mem, TRANSPARENT);
            /* 逐段排：图标 → 文案 → [Ctrl+A] 全屏 → [Esc] 退出 */
            let mut cx = x + 14 + 16 + 8;
            let base = y + h / 2;
            SetTextColor(self.mem, rgb(pal.icon));
            let mut rc = RectPos {
                left: cx,
                top: y,
                right: cx + self.text_metrics(&tip).0,
                bottom: y + h,
            };
            DrawTextW(self.mem, tip.as_ptr(), tip.len() as i32, &mut rc, DT_VCENTER | DT_SINGLELINE);
            cx = rc.right + 16;
            for (cap, word) in [("Ctrl+A", "全屏"), ("Esc", "退出")] {
                let word_u: Vec<u16> = word.encode_utf16().collect();
                let u: Vec<u16> = cap.encode_utf16().collect();
                let cw = (self.text_metrics(&u).0 + 8).max(18);
                let top = base - 9;
                self.pfill_round(cx, top, cx + cw, top + 18, 3, pal.key_edge);
                self.pfill_round(cx + 1, top + 1, cx + cw - 1, top + 17, 2, pal.key_bg);
                SetTextColor(self.mem, rgb(pal.icon));
                let mut krc = RectPos {
                    left: cx,
                    top,
                    right: cx + cw,
                    bottom: top + 18,
                };
                DrawTextW(
                    self.mem,
                    u.as_ptr(),
                    u.len() as i32,
                    &mut krc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                cx += cw + 4;
                SetTextColor(self.mem, rgb(pal.text2));
                let mut wrc = RectPos {
                    left: cx,
                    top: y,
                    right: cx + self.text_metrics(&word_u).0,
                    bottom: y + h,
                };
                DrawTextW(
                    self.mem,
                    word_u.as_ptr(),
                    word_u.len() as i32,
                    &mut wrc,
                    DT_VCENTER | DT_SINGLELINE,
                );
                cx = wrc.right + 10;
            }
            SelectObject(self.mem, oldf);
            DeleteObject(f);
        }
        self.solidify([x - 1, y - 1, w + 2, h + 2]);
    }

    /// 长截图提示条要写的那句话（布局与绘制**必须**读同一个字符串，
    /// 否则量出来的宽度和画出来的字对不上，胶囊会一边多一截或少一截）。
    fn long_msg(&self) -> String {
        /* 撞上限之后，这条常驻胶囊就是**唯一的解释**（横幅那句真机上画了不显示，
           见 `Ctx::long_capped` 的注释）。所以它退出长截图模式后还要继续挂着。 */
        if self.long_capped {
            return format!("已到 {LONG_MAX_H}px 上限：长截图结束，可保存 / 复制 / 贴图");
        }
        let h = self.long_shot.as_ref().map(|l| l.h).unwrap_or(0);
        if h > 0 {
            format!("长截图中：滚动鼠标滚轮继续 · Esc 结束 · 已拼 {h}px")
        } else {
            "长截图中：滚动鼠标滚轮继续 · Esc 结束".to_string()
        }
    }

    /// 量长截图提示条。与 `hint_layout` 同一套纪律：只在布局段算一次，
    /// 绘制（`draw_long_hint`）与 `over_ui` 读同一份矩形。
    fn long_hint_layout(&mut self) {
        self.long_hint = [0; 4];
        /* `long_capped` 也要画：撞上限时 `long_on` 已经为 false，但用户必须看见
           "为什么滚不动了"。这条胶囊和长截图期间那条同一个位置、同一套绘制。 */
        if !self.long_on && !self.long_capped {
            return;
        }
        let msg = self.long_msg();
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        unsafe {
            let f = CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f);
            SetBkMode(self.mem, TRANSPARENT);
            let u: Vec<u16> = msg.encode_utf16().collect();
            /* 左内距 14 + 红点 10 + 间距 10 + 右内距 14 */
            let w = self.text_metrics(&u).0 + 48;
            SelectObject(self.mem, oldf);
            DeleteObject(f);
            let h = 40;
            let x = ((self.w - w) / 2).clamp(4, (self.w - w - 4).max(4));
            self.long_hint = [x, 18, w, h];
        }
    }

    /// 画长截图提示条。**常驻**（owner：「要提示用户在长截图」）——
    /// 它不属于 `notice`（那个到点会消失），所以走自己的一对字段 + 自己的绘制。
    fn draw_long_hint(&mut self) {
        if self.long_hint[2] <= 0 {
            return;
        }
        let [x, y, w, h] = self.long_hint;
        let pal = self.pal;
        /* 与 `hint` 同一套"先画大一圈 edge 当描边"的差集思路 */
        self.pfill_round(x - 1, y - 1, x + w + 1, y + h + 1, 13, pal.edge);
        self.pfill_round(x, y, x + w, y + h, 12, pal.bg);
        /* 红点 = "正在拼"的通用语义（录屏那种），颜色仍取主题 accent，不写死 */
        self.pdisc_aa((x + 19) as f32, (y + h / 2) as f32, 5.0, pal.accent);
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        let msg: Vec<u16> = self.long_msg().encode_utf16().collect();
        unsafe {
            let f = CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f);
            SetBkMode(self.mem, TRANSPARENT);
            SetTextColor(self.mem, rgb(pal.icon));
            let mut rc = RectPos {
                left: x + 34,
                top: y,
                right: x + w - 14,
                bottom: y + h,
            };
            DrawTextW(
                self.mem,
                msg.as_ptr(),
                msg.len() as i32,
                &mut rc,
                DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(self.mem, oldf);
            DeleteObject(f);
        }
        /* GDI 只写 RGB 不写 alpha —— 含描边那一圈都要固化，否则真机透底 */
        self.solidify([x - 1, y - 1, w + 2, h + 2]);
    }

    fn present(&mut self) {
        unsafe {
            let hwnd = CUR.load(std::sync::atomic::Ordering::SeqCst);
            let size = Size {
                cx: self.w,
                cy: self.h,
            };
            let src = Point { x: 0, y: 0 };
            let blend = BlendFunction {
                blend_op: AC_SRC_OVER,
                blend_flags: 0,
                source_constant_alpha: 255,
                alpha_format: AC_SRC_ALPHA,
            };
            let mut r = RectPos::default();
            GetWindowRect(hwnd, &mut r);
            let dst = Point {
                x: r.left,
                y: r.top,
            };
            let sdc = GetDC(0);
            UpdateLayeredWindow(
                hwnd,
                sdc,
                &dst,
                &size,
                self.mem,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
            ReleaseDC(0, sdc);
        }
    }

    /// 是不是已经有"能用"的选区（>8px）。工具栏只在框选之后才出现。
    fn has_sel(&self) -> bool {
        matches!(self.sel, Some([_, _, w, h]) if w > 8 && h > 8)
    }

    fn render(&mut self) {
        self.bar_layout();
        /* 二级条的矩形依赖主条矩形，所以**必须在 `bar_layout` 之后**算 */
        self.subbar_layout();
        /* 下拉的锚点是二级条里的某一格 → 必须排在 `subbar_layout` 之后 */
        self.drop_layout();
        /* 内嵌取色面板的锚点也是二级条里的某一格（当前色色块）→ 同样排在它之后 */
        self.color_panel_layout();
        self.menu_layout();
        /* 「更多」面板的锚点是主条上的格子，且要避开二级条 → 排在两者之后 */
        self.more_layout();
        /* AM-0004：提示条的几何必须在**布局段**算完（`over_ui` 在绘制段要用它） */
        self.hint_layout();
        /* ⑤ 长截图的常驻提示条同理：几何要在 `over_ui` 之前算好 */
        self.long_hint_layout();
        self.fill_base();
        self.draw_ops();
        /* 正在拖的那一笔：先 take 出来画（draw_op 要 &mut self，而 Op 在 self 里会冲突），
           画完放回去。用户拖的时候就能看到结果，而不是松手才出现。 */
        let pv = self.preview.take();
        if let Some(op) = pv.as_ref() {
            self.draw_op(op);
        }
        self.preview = pv;
        /* 选中的图片描边：画在图片/标注之上、选区框之下 —— 它表示"这一个 op 被选中"，
           不是选区本身。 */
        self.draw_img_sel();
        /* 光标下窗口的强调色框：画在标注之上、选区框之下 —— 用户先看见"要截谁"，
           再看见选区把手。按下鼠标时 `win_hit` 已被清掉，所以不会有残影。 */
        self.draw_win_hit();
        self.draw_sel();
        /* AM-0004：未选区提示。画在 `draw_sel` 之后、工具栏门禁之前 ——
           它只在"没有选区"时出现，所以与工具栏天然互斥。 */
        self.draw_hint();
        /* 没选区就不画工具栏（owner 2026-11-18 当面提的）：按下 F1 的瞬间它飘在屏幕底部
           中间，既挡住内容、又没有任何可用动作。框选之后才贴到选区下方。 */
        if self.has_sel() {
            self.draw_bar();
            /* 二级条紧跟主条：先主后副，副条压在两者之间的 4px 缝上也不会被主条盖 */
            self.draw_subbar();
            /* 下拉压在最上层浮层之下、二级条之上：它挂在二级条那一格下面，
               后画才不会被二级条盖掉一条边 */
            self.draw_drop();
            self.draw_menu();
            /* 二级面板必须在菜单**之后**画：它要么贴在菜单左侧、要么翻到右侧，
               先画就会被菜单的面板盖掉一条边。 */
            self.draw_sub();
            /* 「更多」面板最后画（它是这组浮层里最晚打开的，压在最上层） */
            self.draw_more();
            /* 内嵌取色面板：它压在主条 / 二级条 / 「更多」面板之上（点开它的那一下就是
               从二级条上点出来的），所以排在这组浮层的**最后**。 */
            self.draw_color_panel();
            self.draw_bar_tip();
        }
        self.draw_keys();
        /* ⑤ 长截图提示条：**常驻**，画在工具栏之后、`notice` 之前 ——
           它比工具栏重要（不滚就出不了图），但没有"刚才那下失败了"那么急。 */
        self.draw_long_hint();
        /* 提示条压在所有面板之上（它是在报告"刚才那下失败了"，不能被工具栏盖住） */
        self.draw_notice();
        /* 放大镜永远画在最上层：它跟着光标走，压在工具栏/提示面板上也比被挡住有用
           （光标真正落到这些面板上时 `loupe_rect` 会返回 None）。 */
        self.draw_loupe();
        /* ★ **洞要在所有浮层画完之后补一遍，且必须在 `present()` 之前**（0.6.15 修 3）。
           上面这一整套（`fill_base` + 所有浮层）都是"从 `base` / `dim` 重算整块画布"，
           洞一定被填掉；不在这里补的话，任何一次重绘（鼠标动一下、提示条刷新、
           接帧成功后的那次 `render`）都会让洞消失 —— 抓帧抓到的是我们自己的冻结帧。
           放在最后而不是 `fill_base` 之后：浮层若压进洞里，也要一起穿掉，
           否则抓帧会带进提示条/边框的一条边。 */
        if let Some(r) = self.long_hole {
            self.punch_hole(r);
        }
        self.present();
    }

    /// 快捷键提示面板（照 Snipaste 放在**右下角**；设计稿 v2.1 §06 的键帽版式保留）。
    ///
    /// 为什么这轮又调：owner 2026-11-18 说"右下角的提示字太小，看不清楚"。
    /// 上一版说明文字只有 13px（125% 缩放下等于 10px 逻辑字），这次整体放大一档：
    /// 说明 15px、键帽 12px、行高 24、内距 12，键列仍锁 116px 保证竖线对齐。
    ///
    /// 中文只能走 `DrawTextW`（点像素画不了字形），所以顺序是"先量宽 → 算面板尺寸 → 再画"。
    fn draw_keys(&mut self) {
        const KCOL: i32 = 116; // 键列固定宽，说明列才能对齐
        const ROW_H: i32 = 24;
        const PAD: i32 = 12;
        const CAP_H: i32 = 18;

        /* 这一版工具栏重排之后，提示面板的文案**必须跟着改** ——
           写着"悬停组按钮展开"而界面上已经没有组按钮，比不提示更糟（坑 #46 的同类）。 */
        let rows: [(&[&str], &str, &str); 7] = [
            (&["框外拖"], "再框一块（多框选）", "右键 移除当前块"),
            (&["再点工具"], "回到选框（可拖选区）", "二级条里改样式"),
            (&["滚轮"], "线条粗细（Shift 4px）", "[ ] 也能调"),
            (&["F"], "形状填充", "二级条可切矩形 / 椭圆"),
            (&["Ctrl", "A"], "选中整屏", "↑↓←→ 微调"),
            (&["Ctrl", "C"], "复制到剪贴板", "Ctrl+S 存到截图库"),
            (&["Esc"], "取消", "中键 贴图　　Ctrl+Z 撤销"),
        ];
        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        let pal = self.pal;
        unsafe {
            let f_key = CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let f_txt = CreateFontW(-15, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f_key);
            SetBkMode(self.mem, TRANSPARENT);

            /* ① 键帽宽 = 字宽 + 左右各 4px，最小 18px（↑↓←→ 这种单字符靠这个保底） */
            let mut caps: Vec<Vec<i32>> = Vec::new();
            let mut cap_txt: Vec<Vec<Vec<u16>>> = Vec::new();
            for (keys, _, _) in rows {
                let mut ws = Vec::new();
                let mut ts = Vec::new();
                for k in keys {
                    let u: Vec<u16> = k.encode_utf16().collect();
                    ws.push((self.text_metrics(&u).0 + 8).max(18));
                    ts.push(u);
                }
                caps.push(ws);
                cap_txt.push(ts);
            }

            /* ② 说明文字改用 15px 量宽；次级说明前置 12px 间距 */
            SelectObject(self.mem, f_txt);
            let mut descs: Vec<(Vec<u16>, Vec<u16>, i32, i32)> = Vec::new();
            let mut inner_w = 0;
            for (_, desc, extra) in rows {
                let d: Vec<u16> = desc.encode_utf16().collect();
                let e: Vec<u16> = extra.encode_utf16().collect();
                let dw = self.text_metrics(&d).0;
                let ew = if e.is_empty() { 0 } else { self.text_metrics(&e).0 + 12 };
                /* +8 是右侧留白：不留的话最长那行（Ctrl+Shift+S 另存为…）会正好贴到面板边框上 */
                inner_w = inner_w.max(KCOL + dw + ew + 8);
                descs.push((d, e, dw, ew));
            }
            let pw = (inner_w + PAD * 2).min(self.w - 32);
            let ph = PAD * 2 + ROW_H * rows.len() as i32;
            /* 右下角，离屏幕边 24px（Snipaste 的提示位置） */
            let bx = (self.w - pw - 24).max(4);
            let by = (self.h - 24 - ph).max(4);
            self.keys = [bx, by, pw, ph];
            self.bar_plate(bx, by, pw, ph, 8);

            /* ③ 逐行画：键帽 → 说明 → 次级说明 */
            for i in 0..rows.len() {
                let ry = by + PAD + i as i32 * ROW_H;
                SelectObject(self.mem, f_key);
                let mut kx = bx + PAD;
                for (j, u) in cap_txt[i].iter().enumerate() {
                    let kw = caps[i][j];
                    let top = ry + (ROW_H - CAP_H) / 2;
                    self.pfill_round(kx, top, kx + kw, top + CAP_H, 3, pal.key_edge);
                    self.pfill_round(kx + 1, top + 1, kx + kw - 1, top + CAP_H - 1, 2, pal.key_bg);
                    SetTextColor(self.mem, rgb(pal.icon));
                    let mut rc = RectPos {
                        left: kx,
                        top,
                        right: kx + kw,
                        bottom: top + CAP_H,
                    };
                    DrawTextW(
                        self.mem,
                        u.as_ptr(),
                        u.len() as i32,
                        &mut rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                    kx += kw + 3;
                }

                SelectObject(self.mem, f_txt);
                let dx = bx + PAD + KCOL;
                SetTextColor(self.mem, rgb(pal.text2));
                let mut drc = RectPos {
                    left: dx,
                    top: ry,
                    right: bx + pw - PAD,
                    bottom: ry + ROW_H,
                };
                DrawTextW(
                    self.mem,
                    descs[i].0.as_ptr(),
                    descs[i].0.len() as i32,
                    &mut drc,
                    DT_VCENTER | DT_SINGLELINE,
                );
                if !descs[i].1.is_empty() {
                    SetTextColor(self.mem, rgb(pal.text3));
                    let mut erc = RectPos {
                        left: dx + descs[i].2 + 10,
                        top: ry,
                        right: bx + pw - PAD,
                        bottom: ry + ROW_H,
                    };
                    DrawTextW(
                        self.mem,
                        descs[i].1.as_ptr(),
                        descs[i].1.len() as i32,
                        &mut erc,
                        DT_VCENTER | DT_SINGLELINE,
                    );
                }
            }
            SelectObject(self.mem, oldf);
            DeleteObject(f_key);
            DeleteObject(f_txt);
            /* 面板上的字全是 GDI 写的，必须把这块的 alpha 压满，否则真机上字会透底 */
            self.solidify([bx, by, pw, ph]);
        }
    }

    /// 选区把手命中。0 左上 / 1 右上 / 2 左下 / 3 右下 / 4 上中 / 5 下中 / 6 左中 / 7 右中。
    ///
    /// **八个**而不是四个（AM-0006）：四角只覆盖对角线方向，鼠标贴着上下边中间时
    /// 想改高度却没把手可抓，指针也没法给出 `SIZENS`。四角先判（角上优先），
    /// 四边中点各占边中线 ±t 的一小段 —— 与 Snipaste 一致。
    ///
    /// 边中点是**隐形把手**：不额外画任何东西（版式一个字没动），
    /// 靠指针变化告诉用户"这里能拉"。这也是这次加指针才让它成立的原因 ——
    /// 没有指针反馈的隐形把手等于没做。
    ///
    /// **只有 `Tool::Select` 才认把手**（QA 复核后加，修 AM-0006 的 60 处"指针说画、
    /// 点下去却在拉选区"）：15 个绘图/文字工具在 `cursor_kind_at` 里早就 return 了，
    /// 它们根本走不到把手那一支 —— 指针给出的承诺（十字 / 工字 / 小笔）必须和
    /// 点下去的结果一致，否则隐形热区只是在偷偷抢点击。
    /// 这条判断放在 `handle_hit` 里而不是两个调用点，是因为"把手是什么工具的东西"
    /// 属于把手自己的语义，两个调用点（`on_mouse` / `cursor_kind_at`）不该各判一次。
    fn handle_hit(&self, x: i32, y: i32) -> Option<usize> {
        if self.tool != Tool::Select {
            return None;
        }
        let [sx, sy, sw, sh] = self.sel?;
        if sw <= 0 || sh <= 0 {
            return None;
        }
        /* 热区半径随块收缩（QA 复核后加）：常数 6 会把 8×8 / 12×12 / 13×13 这种
           小选区**整块吃光** —— 按在正中间也只是拉把手，块根本拖不动。
           `sw/4` 保证四角的两个热区不会在中线撞上，`max(2)` 保住最小可点面积。
           大块（≥24px 边长）依旧是 6，手感一个字没变。 */
        let t = 6.min(sw / 4).min(sh / 4).max(2);
        /* ① 四角优先（owner ④：角上仍然是对角缩放）——先判角，角上就不会被边抢走 */
        let pts = [(sx, sy), (sx + sw, sy), (sx, sy + sh), (sx + sw, sy + sh)];
        for (i, (cx, cy)) in pts.iter().enumerate() {
            if (x - cx).abs() <= t && (y - cy).abs() <= t {
                return Some(i);
            }
        }
        /* ② **整条边**都能拖（owner ④：「截图框在边框应该也可以拖拉才对，
           而不是只能在四个角拖拉」）。

           0.6.11 这里只认"边中点 ±t"那一个 13px 小窗，边上离中点远一点就成了
           "移动选区" —— 用户看着 2px 蓝框，按上去却是拖整块，怎么拖都不变形。

           判据 = **投影落在边的区间内 + 垂直距离 ≤ t**：
           · 投影用 `[sx, sx+sw]` / `[sy, sy+sh]`（含两端），所以边与角之间没有缝；
           · 垂直距离仍是 ±t（内外各 t），且 t 已被 `sw/4` 收过，
             小选区（8×8）中间那 3×3 像素仍然是"拖整块"，见
             `qa_tiny_selection_is_not_fully_eaten_by_handles`。
           顺序固定：角 → 左右 → 上下。角已经在上面返回了，这里不会互相抢。 */
        let in_y = y >= sy && y <= sy + sh;
        let in_x = x >= sx && x <= sx + sw;
        if in_y && (x - sx).abs() <= t {
            return Some(6);
        }
        if in_y && (x - (sx + sw)).abs() <= t {
            return Some(7);
        }
        if in_x && (y - sy).abs() <= t {
            return Some(4);
        }
        if in_x && (y - (sy + sh)).abs() <= t {
            return Some(5);
        }
        None
    }

    /// 这一刻该用哪支指针。**纯函数**（只读自身状态，不碰 GDI / 不 `SetCursor`），
    /// 所以「未选区 = 十字」「Select + 选区内 = 四向箭头」这些可以逐格断言。
    ///
    /// 顺序就是优先级，别乱调：
    /// ① 面板（主条 / 二级条 / 下拉 / 菜单 / 二级面板 / 提示卡 / 快捷键面板）→ 系统箭头；
    /// ② **拖拽手势进行中 → 锁定成这次手势**（新框 → 十字；移动选区 / 拖图片 → 四向箭头；
    ///    拉把手 → 那个方向），一次手势按下即定死，拖起来不再改主意；
    /// ③ 文字工具 → 工字（哪怕已经在选区内，用户下一步就是打字）；
    /// ④ 铅笔 / 荧光笔 / 橡皮擦 → 各自的单色小笔；
    /// ⑤ Select → 把手方向 / 选区内四向箭头 / 其余十字；
    /// ⑥ 其它绘图工具 → 十字。
    fn cursor_kind_at(&self, x: i32, y: i32) -> CursorKind {
        if self.over_ui(x, y) {
            return CursorKind::Arrow;
        }
        /* **拖拽进行中：指针冻结成本次手势，全程不再按几何重算。**
           （AM-0006 二轮补，QA 复现 / lead 拍板）

           为什么必须有这一条：`on_move` 在 `r[2] > 6 && r[3] > 6` 不满足时**拒绝写入**
           `sel`（缩到 7px 下限、或把手被拉过对边时 `resize_sel` 会给出负的宽高），
           于是 `sel` 冻住、而光标还在继续走。走出那个**已经被冻住**的把手热区之后
           `handle_hit` 返回 None，指针就从斜箭头掉成四向箭头，往回拖又跳回来 ——
           一次拖拽里闪好几次。

           优先级：`over_ui` 之后（面板永远让给系统箭头）、工具判断之前
           （"我正在拉"比"我这个工具是什么"更该被承诺）。`Drag::Draw` 与 `None`
           不锁，落回工具判断 —— 画笔拖拽时该显示的就是画笔。
           这与必修 1 是同一类缺陷的两端：必修 1 管"按下之前"（把手只在 Select 下算数），
           这一条管"按下之后"（拖起来就不再改主意）。 */
        match self.drag {
            Drag::NewSel => return CursorKind::Cross,
            Drag::MoveSel | Drag::MoveImg(_) => return CursorKind::SizeAll,
            Drag::Resize(i) => return handle_cursor(i),
            _ => {}
        }
        /* 文字 = 工字，**含输入框开着的那段时间**（owner：「光标改成和其他搜索界面
           一样」—— 主程序搜索框就是工字）。判据认状态、不只认工具：`editor != 0`
           表示"这一刻正在打字"，哪怕工具已经被别的路径换过（例如点击别处先
           `commit_text`、或键盘切工具的瞬间），指针也不许退回十字 ——
           与 `esc_closes_editor` 认同一个状态量。 */
        if self.editor != 0 || self.tool == Tool::Text {
            return CursorKind::IBeam;
        }
        match self.tool {
            Tool::Pen => return CursorKind::Pen,
            Tool::Marker => return CursorKind::Marker,
            Tool::Eraser => return CursorKind::Eraser,
            _ => {}
        }
        if self.tool == Tool::Select {
            if let Some(i) = self.handle_hit(x, y) {
                return handle_cursor(i);
            }
            if let Some(sel) = self.sel {
                if inside(sel, x, y) {
                    return CursorKind::SizeAll;
                }
            }
            return CursorKind::Cross;
        }
        CursorKind::Cross
    }

    /// 按 `(x, y)` 把指针刷成该有的样子。**期望种类变了才 `SetCursor`** ——
    /// 每帧无条件设一次会让光标在"自己画的"和"系统恢复的"之间来回抖（肉眼就是闪）。
    /// 返回是否真的换了。
    fn sync_cursor(&mut self, x: i32, y: i32) -> bool {
        let k = self.cursor_kind_at(x, y);
        if k == self.cur_kind {
            return false;
        }
        self.cur_kind = k;
        let h = cursor_handle(k);
        if h != 0 {
            unsafe {
                SetCursor(h);
            }
        }
        true
    }

    /// 这一下滚轮该改谁 —— **返回 true = 有字段真的变了**。
    ///
    /// 从 `WM_MOUSEWHEEL` 里抽出来的：`wnd_proc` 只负责"坐标换算 + 取 ticks"，
    /// 分派逻辑放在这里才能被单测逐路断言（内联在消息循环里根本没法测）。
    ///
    /// **AM-0007 修 1**（owner：「滚轮控制粗细有时候会卡住」）。老判据是
    /// `subbar_hit`（命中任何一格就吃掉）→ `over_ui`（命中主条/二级条就吃掉），
    /// 于是鼠标停在**主条或二级条**上时滚轮完全没反应 —— 而那一带正好在选区正下方，
    /// 是手最容易停的位置。再加上反馈胶囊就画在光标右下、正压着二级条，
    /// 用户看到的画面就是"胶囊卡在那儿压住控件，怎么滚都不动"。
    ///
    /// 现在的判据（对齐 Snipaste：**滚轮就是线宽的唯一入口**）：
    /// ① 文字输入框开着 → 整条滚轮让路（正在打字，不该顺手改线宽）；
    /// ② 二级条的滑块 / 数值格 → 强度；
    /// ③ 二级条的字号框 / A 钮 → 字号档位；
    /// ④ 展开的下拉 / 菜单 / 二级面板 / 提示卡 / 快捷键卡 → 吃掉（有模态语义的浮层，
    ///    而且它们本来就写着字，滚它们不该顺手改任何值）；
    /// ⑤ 其余任何位置 → 线宽。含主条上、二级条的其它格、选区内空白 ——
    ///    "其余"必须是兜底而不是例外，否则"卡住"还会从别的格子上冒出来。
    ///
    /// ④ 只按**落点**判，不按"有没有开"全局判：浮层开着但光标停在选区里时仍要能改线宽，
    /// 否则又变回"卡住"（用户打开了字体下拉，随后想调粗细 → 没反应）。
    ///
    /// `ticks` 用**格**而不是原始 delta（120）：调用方除过 120 了，单测也好写。
    fn wheel_at(&mut self, x: i32, y: i32, ticks: i32, shift: bool) -> bool {
        if ticks == 0 {
            return false;
        }
        let step = if shift { 4 } else { 1 };
        /* **步数要乘上幅度**（QA 一轮指出）：`wheel_ticks` 会把一次 600 的 delta
           折成 5 格，老写法只取符号 → 快速滚一下也只走 1 步，手感是"滚很快但很慢"。
           这里 `ticks` 带符号，`step * ticks` 天然给出方向和幅度。 */
        let d = step * ticks;
        /* ⑤ **长截图模式：滚轮不再改任何值，而是"往下接一屏"**（owner ⑤）。
           必须是第一判据 —— 它换的是整场会话的滚轮语义，其余四路都不该插手；
           放在后面就会被"输入框 / 浮层 / 线宽"其中一条先吃掉，用户滚半天没反应。 */
        if self.long_on {
            return self.long_scroll(ticks);
        }
        /* ① 文字输入框开着：最"模态"的一个状态，滚轮一律不穿透 */
        if self.editor != 0 {
            return false;
        }
        /* ② ③ 二级条上两个**真的会消费滚轮**的控件 —— 必须先判，
           否则会掉到 ⑤ 去改线宽（"滚滑块把粗细改了"正是老代码最怕的串台） */
        match self.subbar_hit(x, y) {
            Some(SubKind::Slider) | Some(SubKind::Value) => {
                let before = self.strength;
                self.strength = (self.strength + d).clamp(1, 10);
                let changed = self.strength != before;
                self.render();
                return changed;
            }
            Some(SubKind::FontSize) | Some(SubKind::SizeA) => {
                let n = TEXT_SIZES.len() as i32;
                let before = self.text_sel;
                self.text_sel = ((self.text_sel as i32 + d).clamp(0, n - 1)) as usize;
                let changed = self.text_sel != before;
                self.render();
                return changed;
            }
            /* 二级条的其它格（笔尖预览 / 色板 / 形态开关 / 填充 / 粗斜体…）：
               **不再吃掉** —— 落到 ⑤ 改线宽（AM-0007 修 1 的核心改动） */
            _ => {}
        }
        /* ④ 浮层 / 卡片：按落点判（理由见函数头） */
        if wheel_over_float(self, x, y) {
            return false;
        }
        let before = self.width;
        self.width = (self.width + d).clamp(W_MIN, W_MAX);
        if self.width == before {
            /* 已经顶到 W_MIN / W_MAX：不再刷提示（否则用户会以为滚轮还在动，
               只是"看不出变化"——那正是这次要消灭的观感） */
            return false;
        }
        /* 反馈只在**有选区**时给：没有选区时 `hint` 卡片占着顶部提示位，
           和 `notice` 是同一槽互斥的（见 `hint_layout`），弹一句会把引导卡顶掉，
           首屏会像闪了一下。没有选区时线宽本身也没有对象。 */
        if self.has_sel() {
            /* 文案**自解释**（owner 拍的口径）：`Select` 这类不消费线宽的工具上
               光写「线宽 6」是"有反应但画面没变"，得说清"什么时候生效"；
               铅笔/矩形这些真会用它的工具上保持最短形式，不要吓人。

               **数字报的是生效笔宽**（`eff_width`），不是内部档位：荧光笔一档
               实际长 2px，报档位的话用户会看到"12 → 13"而画面上多了 2px。 */
            let w = self.eff_width();
            let msg = if self.uses_width() {
                format!("线宽 {w}")
            } else {
                format!("线宽 {w}（切画笔生效）")
            };
            self.show_notice_near(msg, x, y, WIDTH_NOTICE_MS);
        }
        self.render();
        true
    }

    /* ---------------- 取色器 / 窗口识别 ---------------- */

    /// 读**冻结帧原始像素**（BGRA，`base`）。越界夹到边缘 —— 屏幕边上的取色不该返回黑。
    ///
    /// 绝不能读 `bits`：那是"压暗 + 标注"之后的合成结果，取色器会取到被压暗的颜色，
    /// 用户拿这串 RGB 去用（owner 的取色器就是给设计/开发对色值用的）会直接错。
    fn sample_base(&self, x: i32, y: i32) -> (u8, u8, u8) {
        if self.w <= 0 || self.h <= 0 {
            return (0, 0, 0);
        }
        let xx = x.clamp(0, self.w - 1);
        let yy = y.clamp(0, self.h - 1);
        let o = ((yy as usize) * (self.w as usize) + xx as usize) * 4;
        if o + 3 >= self.base.len() {
            return (0, 0, 0);
        }
        let p = unsafe { self.base.as_ptr().add(o) };
        unsafe { (*p.add(2), *p.add(1), *p) }
    }

    /// 这个点是不是压在要交互的面板上（放大镜要收起，别挡住按钮）。
    fn over_ui(&self, x: i32, y: i32) -> bool {
        (self.has_sel() && inside(self.bar, x, y))
            || (self.has_sel() && self.subbar[2] > 0 && inside(self.subbar, x, y))
            || (self.menu_open && inside(self.menu, x, y))
            || (self.drop.is_some() && self.drop_rect[2] > 0 && inside(self.drop_rect, x, y))
            || (self.sub_open.is_some() && self.sub[2] > 0 && inside(self.sub, x, y))
            /* 「更多」面板：它叠在主条/二级条之上，鼠标扫过时放大镜要收起、
               指针要是箭头 —— 和其它面板同一条判据（漏了就是滚轮/放大镜穿帮）。 */
            || (self.more_open && self.more[2] > 0 && inside(self.more, x, y))
            /* AM-0004：提示条也要让放大镜让位 —— 否则鼠标扫过提示条时，
               放大镜会盖在它上面，用户读不了那行字。 */
            || (self.hint[2] > 0 && inside(self.hint, x, y))
            /* ⑤ 长截图的常驻提示条同理（它是**那一整段时间里唯一在说"现在在长截图"的东西**，
               被放大镜盖住就白写了）。 */
            || (self.long_hint[2] > 0 && inside(self.long_hint, x, y))
            /* AM-C1 内嵌取色面板：它是一块有交互的浮层（要拖 SV 方块 / 色相条），
               放大镜盖在它上面就没法取色了。 */
            || (self.color_open && self.color_panel[2] > 0 && inside(self.color_panel, x, y))
            || inside(self.keys, x, y)
    }

    /// 放大镜面板矩形；None = 这一帧不显示。
    fn loupe_rect(&self) -> Option<[i32; 4]> {
        /* ★ **长截图期间一律不画放大镜**（0.6.15 真机根因 2，别删）。
           放大镜跟着光标走，而注入滚轮会把光标搬到**选区中心** —— 它必然落在洞里，
           两个后果都是硬的：
           ① 抓帧抓到的是"我们的放大镜 + 底下的页面"：`long_grab_changed` 拿这一帧
              与 `base` 比，**只有放大镜变了也算"变了"**，于是"这一滚到底生效没有"
              永远判成"生效"，兜底那条 PostMessage 路径再也不会被触发；
           ② 就算拼上去，长图里也是一块 8 倍放大的糊图。
           所以长截图不进"画不画放大镜"的权衡：直接不画。取色器（`C 键`）在长截图里
           没有意义（滚一屏就变一次取样点），不显示它不影响任何可用动作。 */
        if self.long_on {
            return None;
        }
        if self.editor != 0 {
            return None;
        }
        let (x, y) = self.mouse?;
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return None;
        }
        if self.over_ui(x, y) {
            return None;
        }
        Some(loupe_at(x, y, self.w, self.h))
    }

    /// 光标下窗口矩形（客户区坐标，已 clamp 进虚拟桌面）。
    fn window_rect_at(&self, x: i32, y: i32) -> Option<[i32; 4]> {
        let h = unsafe { pick_window_hwnd(self.ox + x, self.oy + y) };
        if h == 0 {
            return None;
        }
        let r = unsafe { win_screen_rect(h) }?;
        clamp_rect(
            [r[0] - self.ox, r[1] - self.oy, r[2], r[3]],
            self.w,
            self.h,
        )
    }

    /// 这一刻该高亮的窗口。拖拽中 / 压在已有选区上 / 压在面板上都不识别：
    /// 前者是"按下即清高亮"，后两者是"正在改选区，别再闪一个框"。
    fn hover_window(&self, x: i32, y: i32) -> Option<[i32; 4]> {
        /* ★ 长截图期间也不画窗口高亮框（与 `loupe_rect` 同一条纪律）。
           它画在光标下那个窗口的整个矩形上 —— 选区里那一半同样会**进帧**：
           `long_grab_changed` 会把"高亮框出现 / 消失"当成页面滚了，
           拼进长图则是一条 2px 的强调色边。
           ⚠️ 只加这一条门禁，`over_ui` 的其它作用（命中、滚轮不吃线宽）一概不动。 */
        if self.long_on {
            return None;
        }
        if self.editor != 0 || self.over_ui(x, y) {
            return None;
        }
        if self.areas.iter().any(|a| inside(*a, x, y)) {
            return None;
        }
        let r = self.window_rect_at(x, y)?;
        if Some(r) == self.sel {
            return None;
        }
        Some(r)
    }

    /// 取色器当前色值文本；放大镜没显示时 None（C 键退回「叉号图章」快捷键）。
    fn color_text(&self) -> Option<String> {
        let (x, y) = self.mouse?;
        self.loupe_rect()?;
        let (r, g, b) = self.sample_base(x, y);
        Some(if self.hex {
            fmt_hex(r, g, b)
        } else {
            fmt_rgb(r, g, b)
        })
    }

    /// 光标下窗口的 2px 强调色框。画在标注之上、选区框之下。
    fn draw_win_hit(&mut self) {
        let Some(r) = self.win_hit else { return };
        if r[2] <= 2 || r[3] <= 2 {
            return;
        }
        let c = self.pal.accent;
        self.pframe(r[0], r[1], r[0] + r[2], r[1] + r[3], 2, c);
    }

    /// 放大镜面板：取样网格 + 中心像素描边 + 坐标 + 色块/色值 + 两行提示。
    ///
    /// 取样走 `base`（冻结帧），所以压暗、窗口高亮、标注都不会污染取到的颜色。
    fn draw_loupe(&mut self) {
        let Some([px, py, pw, ph]) = self.loupe_rect() else {
            return;
        };
        let (mx, my) = match self.mouse {
            Some(v) => v,
            None => return,
        };
        let (cr, cg, cb) = self.sample_base(mx, my);

        /* 先把 23×17 个源像素抄进临时缓冲：draw 要 &mut self，不能一边借 base 一边 put。 */
        let sw = LOUPE_W / LOUPE_ZOOM;
        let sh = LOUPE_H / LOUPE_ZOOM;
        let sx0 = mx - sw / 2;
        let sy0 = my - sh / 2;
        let mut tile = Vec::with_capacity((sw * sh * 4) as usize);
        for yy in 0..sh {
            for xx in 0..sw {
                let (r, g, b) = self.sample_base(sx0 + xx, sy0 + yy);
                tile.extend_from_slice(&[r, g, b, 255]);
            }
        }

        /* AM-0004：圆角 10 → 12 */
        self.bar_plate(px, py, pw, ph, 12);
        let gx = px + LOUPE_PAD;
        let gy = py + LOUPE_PAD;
        for yy in 0..LOUPE_H {
            let row = (yy / LOUPE_ZOOM) as usize * sw as usize;
            for xx in 0..LOUPE_W {
                let o = (row + (xx / LOUPE_ZOOM) as usize) * 4;
                self.put(gx + xx, gy + yy, tile[o], tile[o + 1], tile[o + 2], 1.0);
            }
        }
        /* 像素网格：每 8px 一条极淡的线。没有它 8 倍放大看着像一张模糊的图，
           用户分不清"取的是不是这一个像素"。 */
        for i in 1..sw {
            self.pline_a(
                gx + i * LOUPE_ZOOM,
                gy,
                gx + i * LOUPE_ZOOM,
                gy + LOUPE_H - 1,
                1,
                0x000000,
                0.10,
            );
        }
        for j in 1..sh {
            self.pline_a(
                gx,
                gy + j * LOUPE_ZOOM,
                gx + LOUPE_W - 1,
                gy + j * LOUPE_ZOOM,
                1,
                0x000000,
                0.10,
            );
        }
        self.pframe(gx - 1, gy - 1, gx + LOUPE_W, gy + LOUPE_H, 1, self.pal.edge);

        /* 中心像素描边：白色外框 + 黑色内框，中心那一像素本身要露出来（8×8）。
           参考 `Snip.tsx` 的 9px 取样框，但那里是白色实心，会盖住取到的颜色。 */
        let ccx = gx + LOUPE_W / 2;
        let ccy = gy + LOUPE_H / 2;
        self.pframe(ccx - 5, ccy - 5, ccx + 5, ccy + 5, 1, 0xFFFFFF);
        self.pframe(ccx - 4, ccy - 4, ccx + 4, ccy + 4, 1, 0x000000);

        /* 信息区：坐标 / 色块 + 色值 / 两行提示 */
        let iy = gy + LOUPE_H;
        let hy = iy + LOUPE_INFO_H;
        let coord = format!("({}, {})", self.ox + mx, self.oy + my);
        let value = if self.hex {
            fmt_hex(cr, cg, cb)
        } else {
            fmt_rgb(cr, cg, cb)
        };
        self.pfill(gx + 2, iy + 26, gx + 22, iy + 46, ((cr as u32) << 16) | ((cg as u32) << 8) | cb as u32);
        /* 边框用图标墨色：色块可能是纯黑，深色面板上用 `edge_out` 会整块看不见 */
        self.pframe(gx + 2, iy + 26, gx + 22, iy + 46, 1, self.pal.icon);

        let face: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        unsafe {
            let f_small = CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let f_val = CreateFontW(-15, 0, 0, 0, FW_BOLD, 0, 0, 0, 134, 0, 0, 4, 0, face.as_ptr());
            let oldf = SelectObject(self.mem, f_small);
            SetBkMode(self.mem, TRANSPARENT);

            SelectObject(self.mem, f_small);
            SetTextColor(self.mem, rgb(self.pal.text2));
            let u: Vec<u16> = coord.encode_utf16().collect();
            let mut rc = RectPos {
                left: gx + 2,
                top: iy + 4,
                right: gx + LOUPE_W,
                bottom: iy + 24,
            };
            DrawTextW(self.mem, u.as_ptr(), u.len() as i32, &mut rc, DT_SINGLELINE);

            SelectObject(self.mem, f_val);
            SetTextColor(self.mem, rgb(self.pal.icon));
            let u2: Vec<u16> = value.encode_utf16().collect();
            let mut rc2 = RectPos {
                left: gx + 30,
                top: iy + 26,
                right: gx + LOUPE_W,
                bottom: iy + 48,
            };
            DrawTextW(
                self.mem,
                u2.as_ptr(),
                u2.len() as i32,
                &mut rc2,
                DT_SINGLELINE | DT_VCENTER,
            );

            SelectObject(self.mem, f_small);
            SetTextColor(self.mem, rgb(self.pal.text3));
            /* AM-0004：两行提示压成**一行**（`LOUPE_HINT_H` 36 → 20）。
               两行的**全部信息仍在**（"按 C 复制颜色值" 与 "Shift 切 RGB/HEX"），
               只是用 `·` 连成一句 —— 面板矮 16px，遮住的截图内容就少 16px。
               （设计 §4.9：PRD 想把提示彻底移出放大镜、改成"首次进截图态说一次"，
               那需要"首次"状态 = 新行为，本轮不采纳。） */
            let u3: Vec<u16> = "按 C 复制颜色值 · Shift 切 RGB/HEX".encode_utf16().collect();
            let mut rc3 = RectPos {
                left: gx + 2,
                top: hy + 1,
                right: gx + LOUPE_W,
                bottom: hy + 19,
            };
            DrawTextW(self.mem, u3.as_ptr(), u3.len() as i32, &mut rc3, DT_SINGLELINE);
            SelectObject(self.mem, oldf);
            DeleteObject(f_val);
            DeleteObject(f_small);
        }
        /* GDI 写字只写 RGB，不写 alpha；不固化的话真机上字会透底（见 `solidify`）。 */
        self.solidify([px, py, pw, ph]);
    }
}

extern "system" {
    fn GetWindowRect(h: Hwnd, r: *mut RectPos) -> i32;
}

/* ---------------- 窗口识别（光标下的顶层窗口） ----------------

   为什么不能只调一次 `WindowFromPoint`：覆盖层本身是整屏 topmost 的 layered 窗口，
   那个 API 永远返回它自己。本进程的窗口要**排除**（截图覆盖层 / 贴图窗 / 托盘菜单 /
   启动页），于是拿到本进程句柄后必须沿 z 序往下找第一个"别人的、可见的、含这个点"的窗口。

   `GetAncestor(GA_ROOT)` 把子控件（按钮、输入框）归到顶层窗；窗口矩形优先用
   `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` —— 它不含 Win10+ 那圈
   不可见的 8px 缩放边框，截出来才是用户眼睛看到的窗口。 */

const GA_ROOT: u32 = 2;
const GW_HWNDNEXT: u32 = 2;
const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
/// 虚拟桌面 / UWP 挂起窗口会被 DWM "cloaked"：`IsWindowVisible` 仍为真，但用户看不见。
const DWMWA_CLOAKED: u32 = 14;

/// 桌面壳不算"可截的窗口"：桌面本身是整屏矩形，单击空白处会变成"截整屏"。
fn is_desktop_shell(h: Hwnd) -> bool {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..n as usize]);
    matches!(name.as_str(), "Progman" | "WorkerW")
}

/// 这个窗口能不能被"识别"：别人家的、可见、没最小化、有尺寸、包含测试点。
unsafe fn window_ok(h: Hwnd, sx: i32, sy: i32) -> bool {
    if h == 0 {
        return false;
    }
    /* 排除本进程：覆盖层、贴图窗、托盘菜单、启动页全是我们的 */
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, &mut pid);
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    if IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
        return false;
    }
    /* 别的虚拟桌面上的窗口：`IsWindowVisible` 仍是真，但截到的是看不见的窗口。
       DWM 查询失败时**不**排除（老系统没有这个属性），只有明确 cloaked 才跳过。 */
    let mut cloaked = 0u32;
    if DwmGetWindowAttribute(
        h,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut c_void,
        std::mem::size_of::<u32>() as u32,
    ) == 0
        && cloaked != 0
    {
        return false;
    }
    let mut r = RectPos::default();
    if GetWindowRect(h, &mut r) == 0 {
        return false;
    }
    if r.right <= r.left || r.bottom <= r.top {
        return false;
    }
    if sx < r.left || sx >= r.right || sy < r.top || sy >= r.bottom {
        return false;
    }
    !is_desktop_shell(h)
}

/// 窗口的真实可视矩形（屏幕坐标）。DWM 失败 / 返回空矩形时回落 `GetWindowRect`。
unsafe fn win_screen_rect(h: Hwnd) -> Option<[i32; 4]> {
    let mut r = RectPos::default();
    let mut ok = DwmGetWindowAttribute(
        h,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut r as *mut RectPos as *mut c_void,
        std::mem::size_of::<RectPos>() as u32,
    ) == 0;
    if !ok || r.right <= r.left || r.bottom <= r.top {
        r = RectPos::default();
        ok = GetWindowRect(h, &mut r) != 0;
    }
    if !ok || r.right <= r.left || r.bottom <= r.top {
        return None;
    }
    Some([r.left, r.top, r.right - r.left, r.bottom - r.top])
}

/// 把前台强行收回 `h`（长截图收尾用）。
///
/// **为什么需要"强行"**：长截图期间覆盖层挂了 `WS_EX_TRANSPARENT`，用户随便点一下
/// 鼠标，点击就穿到底下那个窗口、前台当场归对方 —— 而我们这边**再也收不到键盘**。
/// 之后按 Esc 没反应、按 Ctrl+C 没反应，用户看到的就是"整个截图界面卡死了"
/// （2026-12-03 真机两次复现：`WM_NULL` 有响应、线程在正常泵消息，
/// 但 `GetForegroundWindow()` 是 `Chrome_WidgetWin_1`）。所以收尾必须把前台拿回来，
/// 否则"按 Esc 之后什么都不能做"仍然是一个卡死。
///
/// 两级尝试，**都必须成对收尾**：
/// ① `SetForegroundWindow`：我们还是前台 / 刚收到过用户输入时能成，最省事；
/// ② `AttachThreadInput` 后再设：文档里唯一被承认的跨进程抢前台手法。
///    **必须 `detach`**，否则两个线程的输入状态永久串在一起（真机症状是
///    Shift/Ctrl 卡住不放，比抢不到前台更难查）。
/// 两级都失败就什么都不做 —— 不报错、不重试：覆盖层是 topmost 且此时已经恢复
/// 可点击，用户点它一下就会激活（点窗口激活不受前台锁限制）。
#[cfg(not(test))]
unsafe fn force_foreground(h: Hwnd) {
    if h == 0 || GetForegroundWindow() == h {
        return;
    }
    SetForegroundWindow(h);
    if GetForegroundWindow() == h {
        return;
    }
    let fg = GetForegroundWindow();
    let tid_fg = GetWindowThreadProcessId(fg, std::ptr::null_mut());
    let tid_me = GetCurrentThreadId();
    if tid_fg == 0 || tid_fg == tid_me {
        return;
    }
    if AttachThreadInput(tid_fg, tid_me, 1) != 0 {
        SetForegroundWindow(h);
        /* 一定要摘（哪怕上面没成功）—— 挂着就是两个线程共享输入状态 */
        AttachThreadInput(tid_fg, tid_me, 0);
    }
}

/// 屏幕坐标 (sx, sy) 下最顶层的"别人的窗口"句柄。
unsafe fn pick_window_hwnd(sx: i32, sy: i32) -> Hwnd {
    let hit = WindowFromPoint(PointI { x: sx, y: sy });
    if hit != 0 {
        let root = GetAncestor(hit, GA_ROOT);
        if window_ok(root, sx, sy) {
            return root;
        }
    }
    /* 覆盖层自己挡住了 WindowFromPoint → 从 z 序顶端往下走。
       `GetTopWindow(0)` 正常返回最顶层窗口；万一为空，就从覆盖层自己的下一个兄弟开始
       （覆盖层此时已经在 z 序里，两者等价）。
       4096 上限只是防 API 异常时死循环，正常桌面几十个窗口就结束。 */
    let mut h = GetTopWindow(0);
    if h == 0 {
        h = GetWindow(CUR.load(std::sync::atomic::Ordering::SeqCst), GW_HWNDNEXT);
    }
    let mut guard = 0;
    while h != 0 && guard < 4096 {
        if window_ok(h, sx, sy) {
            return h;
        }
        h = GetWindow(h, GW_HWNDNEXT);
        guard += 1;
    }
    0
}


/* ---------------- 文本输入 ----------------
   用真正的 EDIT 控件，不用自己收 WM_CHAR —— 只有 EDIT 才吃输入法（中文标注要用）。

   **AM-0007 修 2：这个控件必须是"独立弹窗"，不能是覆盖层的子窗口。**
   覆盖层是用 `UpdateLayeredWindow(ULW_ALPHA)` 上屏的（见 `present`），那一路上
   **系统只合成 ULW 交上去的那张位图，从不合成子窗口** —— 子控件画什么都不上屏。
   owner 的原话是「在输入问题会看不到在哪里输入字体等」：连框都没出现过，
   这比"白底黑字压在白网页上"更彻底。
   改成 `WS_POPUP` + owner = 覆盖层：owned 窗口永远压在 owner 之上，
   ULW 那张合成图不再遮挡它；输入法的候选窗也才跟得住插入点。

   顺带一个**证伪**：老代码的 style 写成 `WS_CHILD | WS_VISIBLE | 0x0080_0000`，
   注释说那是 `ES_AUTOHSCROLL` —— 其实 `0x0080_0000` 是 **`WS_BORDER`**
   （`ES_AUTOHSCROLL` 是 `0x0000_0080`）。也就是说"缺边框"从来不是根因，
   边框一直在（只是跟着子窗口一起没上屏），真正缺的是横向滚动。 */

/// 相对亮度（WCAG 的 sRGB 线性化式，0..1）。只用来判"这个字压在底上还看得清吗"。
///
/// **必须做线性化**（`s/12.92` / `((s+0.055)/1.055)^2.4`）：直接拿 gamma 编码值
/// 加权算出来的"亮度"会把深色区间压平 —— `#000000` 压 `#1A1A18` 会被算成 3.03
/// 的对比度（其实几乎看不清），于是 `edit_fill` 就不会翻底了。
fn rel_luma(c: u32) -> f32 {
    let ch = |v: u32| {
        let s = (v & 0xFF) as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    /* 权重是 WCAG（Rec.709）：红 0.2126 / 绿 0.7152 / 蓝 0.0722 */
    0.2126 * ch(c >> 16) + 0.7152 * ch(c >> 8) + 0.0722 * ch(c)
}

/// 两色的对比度（1..21，WCAG 公式）。1 = 同色，21 = 纯黑压纯白。
fn contrast_ratio(a: u32, b: u32) -> f32 {
    let (la, lb) = (rel_luma(a) + 0.05, rel_luma(b) + 0.05);
    if la > lb {
        la / lb
    } else {
        lb / la
    }
}

/// 文字输入框的**色键**（不是底色 —— owner 2026-11-2x：「文本输入不需要背景色块」）。
///
/// 键色像素会被 `LWA_COLORKEY` 整片抠成透明，于是框内只剩字形与插入符浮在
/// 截图上，框区域里看到的就是底图原像素。**取标注色的补色**，两条理由：
///
/// ① **插入符颜色跟着对**：EDIT 的插入符是 `CreateCaret(hwnd, NULL, ..)` 画出来的
///    实心光标，按 XOR 落到窗口自己的像素上 —— 底色是键色时，光标像素正好 =
///    键色的反色 = **标注色本身**。也就是说"光标和文字同色"，与主程序搜索框一致
///    （owner 的原话就是"光标改成和其他搜索界面一样"）。
/// ② **不会跟墨色撞**：补色与墨色在三个通道上都不相等，`LWA_COLORKEY` 只抠
///    **精确等于**键色的像素，所以字形本体（非抗锯齿时是纯标注色）绝不会被吃掉；
///    抗锯齿的边缘朝补色过渡，观感上是"朝反方向的一圈柔和边缘"（白字 = 暗边缘，
///    正好是截图工具想要的那种厚度感），不会出现撞色描边。
///
/// 唯一的边界：标注色若是**正好 50% 灰**，补色与它只差 1/255 —— 抗锯齿边缘几乎
/// 不可见（这是好事），也不会误抠（差 1 就不等于键色）。函数保留"补色等于墨色"
/// 这个理论上不可能的保险分支，免得以后有人改成别的算法时静默失效。
fn edit_key_color(ink: u32) -> u32 {
    let ink = ink & 0x00FF_FFFF;
    let key = (!ink) & 0x00FF_FFFF;
    if key == ink {
        /* 走不到（要求 ink == !ink）；真撞上就把蓝通道挪一档，保证"不等于键色" */
        (key ^ 0x0000_00FF) & 0x00FF_FFFF
    } else {
        key
    }
}

/// 输入框的**兜底底色**：只在色键挂不上（`SetLayeredWindowAttributes` 返回 0）
/// 时使用 —— 那时必须退回"不透明主题底"，绝不能让整块键色上屏。
///
/// 优先跟随主题面板底（`pal.bg`），但当前标注色在它上面看不清时（白字压白卡）
/// 翻到面板的另一侧。翻到另一侧用的是**另一套主题的面板底**，
/// 不引入新色值（仍是 tokens 里的两个底）。
fn edit_fill(color: u32, pal: Palette) -> u32 {
    let other = if rel_luma(pal.bg) > 0.5 {
        Palette::dark().bg
    } else {
        Palette::light().bg
    };
    let here = contrast_ratio(color, pal.bg);
    let there = contrast_ratio(color, other);
    /* 2.5 是经验阈值：低于它时 13~20px 的字已经"糊"了。
       （WCAG 对小字要求 4.5，但这里是用户自己选的标注色 —— 只能挪底，不能改他的颜色。） */
    if here >= 2.5 || here >= there {
        pal.bg
    } else {
        other
    }
}

/// 文字输入框的几何（AM-0007 修 2 ③）：返回**画布坐标**的 `[x, y, w, h]`。
///
/// 三条约束都来自 owner 的实拍：
/// ① 框要落在**文字将要出现的地方**：`Op::Text` 的左上角就是点击点
///    （见 `draw_op` 里 `DrawTextW` 的 `rect.top = *y`），所以输入时看到的位置
///    与提交后文字的位置必须同一个（老版框整个浮在点击点上方一个字号高）；
/// ② 宽高随字号变：老版固定 `460 × (px + 10)`，小字号空得离谱、32 号又装不下；
/// ③ **整块夹进画布**：老版 x/y 直接来自点击点，点在屏幕右/下边缘时框算出界，
///    用户连框都找不到 —— 这就是"看不到在哪里输入"的另一半原因。
fn text_edit_rect(x: i32, y: i32, px: i32, cw: i32, ch: i32) -> [i32; 4] {
    let px = px.clamp(8, 200);
    let cw = cw.max(1);
    let ch = ch.max(1);
    /* 高 = 字号 + 上下各 4px（3px 文字留白 + 1px 余量，插入符放得下） */
    let h = (px + 8).max(20).min((ch - 8).max(20));
    /* 宽 = 约 18 个字宽（够写一句标注），下限 120 保证"点击落点够宽" */
    let w = (px * 18).clamp(120, 640).min((cw - 8).max(40));
    /* 左上角比点击点内缩 **2px**（只剩 EDIT 自己的内距；1px 边框随 `WS_BORDER`
       一起去掉了）。位置刻意与老版**逐像素相同** —— 客户端原点随边框消失往外走了
       1px，窗口跟着收 1px 才对得上，否则打字时看到的位置与提交后落下的位置差 1px，
       框一旦透明，这 1px 就变成肉眼可见的"字跳了一下"。 */
    let bx = (x - 2).clamp(4, (cw - w - 4).max(4));
    let by = (y - 2).clamp(4, (ch - h - 4).max(4));
    [bx, by, w, h]
}

fn edit_class() -> &'static [u16] {
    &[69, 68, 73, 84, 0] // "EDIT"
}

impl Ctx {
    unsafe fn start_text(&mut self, x: i32, y: i32) {
        self.commit_text();
        let face: Vec<u16> = FONTS[self.font].encode_utf16().chain(std::iter::once(0)).collect();
        let hwnd = CUR.load(std::sync::atomic::Ordering::SeqCst);
        /* 字号跟二级条档位走（所见即所得）；几何交给纯函数夹屏（可单测） */
        let px = text_px(self.text_sel);
        let [bx, by, bw, bh] = text_edit_rect(x, y, px, self.w, self.h);
        /* 配色必须在**建窗口之前**落好：`WM_CTLCOLOREDIT` 会在 `WM_SETFONT`
           的同步重绘里立刻回来，而那一刻 `CTX` 的锁还在调用方（`on_mouse`）手上，
           消息处理里再 `CTX.lock()` 会自锁死（见 `EDIT_INK` 的注释）。

           这里给的是**色键**（不是底色）：键色那片会被下面 `SetLayeredWindowAttributes`
           整片抠掉，于是框内只剩字形 + 插入符浮在截图上（owner：「不需要背景色块」）。 */
        let key = edit_key_color(self.color);
        set_edit_colors(self.color, key);
        /* `WS_POPUP` 的 x/y 是**屏幕坐标**，而这里是画布（客户区）坐标 → 加虚拟桌面原点 */
        let ed = CreateWindowExW(
            /* `WS_EX_LAYERED` = 色键透明的载体。**必须**在建窗时就带上：之后再
               `SetWindowLongW` 加风格会让窗口闪一下（先以不透明键色上屏一帧）。 */
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            edit_class().as_ptr(),
            std::ptr::null(),
            /* 不是 `WS_CHILD` —— 理由见本节抬头。
               **没有 `WS_BORDER`**：色键上屏之后边框就是"一块可见的框"，
               而 owner 要的是"文字直接浮在截图上"。
               `ES_AUTOHSCROLL` 才是老代码注释里以为有、实际没写进去的那个样式。 */
            WS_POPUP | WS_VISIBLE | ES_AUTOHSCROLL,
            self.ox + bx,
            self.oy + by,
            bw,
            bh,
            hwnd,
            0,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null_mut(),
        );
        if ed != 0 {
            /* 挂色键。**必须在 `WM_SETFONT` 之前**：那条消息会同步触发一次重绘，
               晚挂就会先上屏一帧整块键色（闪一下）。
               `bAlpha` 与 `LWA_COLORKEY` 无关（传 0 即可）。
               失败（返回 0）走下面的兜底：**摘掉 `LAYERED` 并退回不透明底** ——
               只留着 `WS_EX_LAYERED` 却没挂属性的窗口根本不上屏，
               那比"有块底色"更糟（用户什么都看不到）。 */
            let keyed = SetLayeredWindowAttributes(ed, rgb(key), 0, LWA_COLORKEY) != 0;
            if !keyed {
                let fallback = edit_fill(self.color, self.pal);
                set_edit_colors(self.color, fallback);
                SetWindowLongW(
                    ed,
                    GWL_EXSTYLE,
                    (WS_EX_TOPMOST | WS_EX_TOOLWINDOW) as isize,
                );
            }
            let f = CreateFontW(
                -px,
                0,
                if self.italic { 120 } else { 0 },
                0,
                if self.bold { FW_BOLD } else { FW_NORMAL },
                if self.italic { 1 } else { 0 },
                0,
                0,
                134,
                0,
                0,
                4,
                0,
                face.as_ptr(),
            );
            SendMessageW(ed, 0x0030, f as usize, 1); // WM_SETFONT
            ShowWindow(ed, SW_SHOW);
            /* 焦点必须落在 EDIT 上才有插入符与输入法；覆盖层在 `commit_text` 里收回焦点。
               注意 `render()` **不碰焦点**，所以「重绘把插入符盖掉」这件事不会发生
               （子窗口时代盖掉它的也不是重绘，而是 ULW 不合成本身）。 */
            SetFocus(ed);
            /* 插入点明确定到 0 号位：新建 EDIT 的插入符偶发停在"框外"（边框/内距上），
               看起来就像没有插入符。 */
            SendMessageW(ed, EM_SETSEL, 0, 0);
            /* ② **插入符换成 1px 细竖条 + 标注色**（owner）。
               时机就是这里：`SetFocus` 之后 EDIT 已建好它自己那个（系统宽度），
               再建一次把它顶掉；放在 `EM_SETSEL` 之后，位置也已经摆好。 */
            set_edit_caret(ed, self.color, px);
            self.editor = ed;
            /* 文字锚点仍是**点击点**（与 `Op::Text` 一致），不是被夹过的框左上角 */
            self.editing = Some((x, y));
            /* 指针立刻切成工字（与主程序搜索框一致）：`WM_SETCURSOR` 要等鼠标动一下
               才来，而文字工具下"点一下就该看到 I 形" —— 也顺手把上一步遗留的十字
               抹掉（老版这里不刷，用户看到的是"框出来了、光标还是十字"）。 */
            self.sync_cursor(x, y);
        }
    }

    unsafe fn commit_text(&mut self) {
        if self.editor == 0 {
            return;
        }
        let n = GetWindowTextLengthW(self.editor);
        let mut buf = vec![0u16; (n + 1) as usize];
        GetWindowTextW(self.editor, buf.as_mut_ptr(), n + 1);
        let s = String::from_utf16_lossy(&buf[..n as usize]);
        DestroyWindow(self.editor);
        /* ② 插入符位图**只能**在窗口销毁之后回收：`DestroyCaret` 随窗口一起发生，
           提前删位图会让系统的插入符指向一块已释放的内存。 */
        free_edit_caret();
        self.editor = 0;
        /* 走"提交"这条路时，之前登记的 Esc 待收尾就没意义了（框已经没了）——
           不清的话它会在下一轮消息循环里对着一个空句柄再收一次。 */
        self.close_pending = None;
        if let Some((x, y)) = self.editing.take() {
            if !s.trim().is_empty() {
                /* 样式**落库时就固化进 Op**：撤销/重做搬的是 op，不是当前工具栏状态 ——
                   只读 `self.*` 的话，改完样式再撤销，旧文字会跟着一起变。 */
                let st = TextStyle {
                    size: text_px(self.text_sel),
                    bold: self.bold,
                    italic: self.italic,
                    family: FONTS[self.font],
                };
                self.ops.push(Op::Text(s, x, y, self.color, st));
                self.redo.clear();
            }
        }
        let hwnd = CUR.load(std::sync::atomic::Ordering::SeqCst);
        SetFocus(hwnd);
    }

    /// 输入框开着时按 Esc 的统一处置：**只销毁输入框，会话继续**。
    ///
    /// 返回 `true` = 这一记 Esc 被输入框**消费**了（调用方不得再走"取消会话"）；
    /// `false` = 输入框根本没开着，Esc 交回会话语义（cancel / 收浮层）。
    ///
    /// **为什么必须在这里判，而不是指望"焦点一定停在 EDIT 上"**（E2E 用例 16 的
    /// 真机 bug）：焦点判断只能拦"键盘消息走正常路由"这一条路 —— 自动化 / E2E
    /// 会把 `WM_KEYDOWN(VK_ESCAPE)` **直接投给覆盖层窗口**（PostMessage 不看焦点），
    /// 还有真实用户在 EDIT 没拿到焦点时（覆盖层非前台的那一瞬间）按 Esc：
    /// 这两路都会落到覆盖层的 `WM_KEYDOWN`，老代码里它直落
    /// `done = cancel()` —— 覆盖层、输入框、已画标注全部消失，用户只是想收输入框。
    /// 所以判据只认**状态**（`editor != 0`），不认焦点。
    ///
    /// 关掉后把焦点还给覆盖层：这样"再按一次 Esc 退出会话"才是真成立的
    /// （老的消息循环轮询那条路销毁输入框后不还焦点，下一记 Esc 会落空）。
    ///
    /// ## ⚠ 但**不许在键还按着的时候搬焦点**（E2E 用例 16 二轮，QA 2026-11-2x 报的
    /// 真机 bug：收掉输入框后 20~40ms 整场被取消）
    ///
    /// 真机时序（QA 20ms 采样，10ms / 90ms 两种按压时长都复现）：
    /// `t=0 focus=EDIT` → `t=20 focus=overlay（输入框已销毁、焦点已还）` →
    /// `t≈40 overlay GONE`。根因不是"Esc 分支写错了"，而是**时序**：
    /// 本函数在 Esc 仍处于**按下**状态时就 `DestroyWindow(EDIT)` + `SetFocus(overlay)`，
    /// 系统会把这一记仍按着的键**补投一次**给新焦点窗口 —— 覆盖层于是收到第二记
    /// `WM_KEYDOWN(0x1B)`，而此刻 `editor` 已被清 0，正好落进"兜底 → 取消会话"，
    /// 用户丢掉了整张截图（含已画的标注）。
    ///
    /// 所以：**Esc 还按着就只登记"待收尾"**（`close_pending`），窗口和焦点一概不动 ——
    /// EDIT 继续持有焦点，补投这件事在结构上不可能发生（键没有换过焦点）。
    /// 键抬起后由消息循环里的 `finish_pending_editor_close` 真正收尾。
    /// 副作用只有一个：松开 Esc 才消失（几毫秒，看不出来）。
    ///
    /// **别只想着 Esc**：这条时序对任何"app 侧销毁焦点窗口"的键都成立。Enter 现在
    /// 只是碰巧安全（补投落到覆盖层的 `_ => {}`），所以本函数吃的是**键态**而不是
    /// 键值 —— 以后再有谁从输入框里"收窗口搬焦点"，套同一个闸门即可。
    unsafe fn esc_closes_editor(&mut self) -> bool {
        /* 生产路径的键态从这里取；单测走 `esc_closes_editor_with`，不依赖物理键盘 */
        self.esc_closes_editor_with(esc_key_down())
    }

    /// `esc_closes_editor` 的**唯一实现**：`key_down` = 这一刻 Esc 还按着吗。
    ///
    /// 抽出来是为了能断言："键按着 → 只登记、窗口与焦点不动"（这正是 bug 的判据），
    /// 而"键已抬起 / 自动化投消息"→ 立刻收（E2E 用例 16 一轮的老行为不许丢）。
    unsafe fn esc_closes_editor_with(&mut self, key_down: bool) -> bool {
        if self.editor == 0 {
            return false;
        }
        /* 这一记 Esc 已经被输入框吃掉了 → 上闸。之后同一次物理按压再冒出来的
           0x1B（补投 / 自动重复 / 队列里本来就两条）一律不再当"退出会话"。
           清除点只有一个：消息循环看到 Esc **物理抬起**（`clear_esc_swallow_if_released`）。 */
        self.esc_swallow = true;
        if key_down {
            /* 只登记，**不动**窗口与焦点（理由见上面那段 ⚠） */
            if self.close_pending.is_none() {
                self.close_pending = Some(std::time::Instant::now());
            }
            return true;
        }
        self.destroy_editor_now();
        true
    }

    /// 这一记 Esc 该不该**退出整个会话**（层级闸门的最后一档）。
    ///
    /// 返回 `true` = 真的退出（已置 `done`）；`false` = 这一记被**丢弃**
    /// （同一记物理按键的补投 / 自动重复，见 `esc_swallow`）。
    ///
    /// **为什么把"置 done"也搬进来**：闸门和动作必须是同一个函数，否则
    /// "判一次、做一次"中间还能再插一条路 —— 单测也断言不到。层级顺序
    /// （输入框 → 更多 → 下拉 → 二级 → 菜单 → 退出）**一个字没变**：本函数只被
    /// 那个最后的 else 分支调用，前面几档照旧先命中。
    fn esc_exits_session(&mut self) -> bool {
        if self.esc_swallow {
            /* 丢掉这一记。**不 cancel、不刷提示、什么都不改** —— 对用户来说
               这一记 Esc 只该"收输入框"，多出来的那一下必须像是没发生过。
               （日志由调用方在**放锁之后**打，见 `wnd_proc` 的 `esc_replay`：
               这里正握着 `CTX`，不做任何 I/O。） */
            return false;
        }
        self.done = Some(Done::cancel());
        true
    }

    /// Esc 物理抬起了就把闩放下（`esc_swallow` 只活在一次物理按压之内）。
    ///
    /// 由消息循环每条消息后调用。**必须在抬键之后清**，不能在"消费"时清 ——
    /// 那等于没有闩：第二记 0x1B 照样会 cancel。也不许按时间清：
    /// 短了漏掉自动重复，长了把用户"再按一次退出"吞掉。
    fn clear_esc_swallow_if_released(&mut self, esc_down: bool) -> bool {
        if !esc_down && self.esc_swallow {
            self.esc_swallow = false;
            return true;
        }
        false
    }

    /// 真收：销毁 EDIT + 焦点还给覆盖层。**只有在没有键按着的时候才允许调用**。
    unsafe fn destroy_editor_now(&mut self) {
        if self.editor != 0 {
            DestroyWindow(self.editor);
            /* ② 插入符位图跟着输入框一起回收（理由见 `free_edit_caret`） */
            free_edit_caret();
            self.editor = 0;
        }
        self.editing = None;
        self.close_pending = None;
        let hwnd = CUR.load(std::sync::atomic::Ordering::SeqCst);
        SetFocus(hwnd);
    }

    /// 延迟收尾：Esc 抬起来了就把待收的输入框真正收掉。返回是否真的收了（要重绘）。
    ///
    /// 由消息循环在**每一条**消息之后调用 —— 抬起那一记的 `WM_KEYUP` 是投给 EDIT 的，
    /// EDIT 不理它，只能靠这里探键态。`key_down` 由调用方传（生产传真实键态，
    /// 单测传构造值），所以这条判据本身不依赖键盘。
    ///
    /// **兜底那条路是唯一"键还按着也搬焦点"的地方**（远程桌面断开、键态丢失，
    /// 待收超过 `EDIT_CLOSE_PENDING_MAX_MS` 强行收尾，否则输入框会挂成关不掉的隐形框）。
    /// 它把"补投的前提"重新凑齐了 —— 键按着、焦点却搬回覆盖层 —— 所以这里
    /// **幂等重申一次 `esc_swallow`**：紧随其后的那一记补投 0x1B 必须被吞掉，
    /// 绝不能变成"长按 Esc 一下还是丢整张截图"（lead/QA 都点过这个口子）。
    /// 重申不会污染正常路径：闩本来就在"消费那一刻"置上了，抬起后由消息循环清。
    unsafe fn finish_pending_editor_close(&mut self, key_down: bool) -> bool {
        let Some(since) = self.close_pending else {
            return false;
        };
        if self.editor == 0 {
            /* 期间被别的路（点击提交 / 会话结束）收掉了：清掉待收标记就完事 */
            self.close_pending = None;
            return false;
        }
        if key_down && since.elapsed().as_millis() < EDIT_CLOSE_PENDING_MAX_MS as u128 {
            return false;
        }
        if key_down {
            /* 兜底强收（键还按着）→ 闩必须按着。见函数头"幂等重申"那段。 */
            self.esc_swallow = true;
        }
        self.destroy_editor_now();
        true
    }
}

/* ---------------- 交付 ---------------- */

fn crop_png(c: &Ctx, r: [i32; 4]) -> Option<Vec<u8>> {
    let (x, y, w, h) = (r[0].max(0), r[1].max(0), r[2], r[3]);
    if w <= 0 || h <= 0 {
        return None;
    }
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for yy in y..(y + h).min(c.h) {
        for xx in x..(x + w).min(c.w) {
            let o = ((yy as usize) * (c.w as usize) + xx as usize) * 4;
            unsafe {
                let p = c.bits.add(o);
                rgba.extend_from_slice(&[*p.add(2), *p.add(1), *p, 255]);
            }
        }
    }
    screen::Shot {
        x: 0,
        y: 0,
        w: w as u32,
        h: h as u32,
        rgba,
    }
    .png()
    .ok()
}

/// 两个矩形有没有交叠（多框选：删块时判断标注还归不归剩下的块）
fn overlap4(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

/// 交叠面积（方块单位）。只给"实在放不下时挑最不坏的那个"用。
fn overlap_area(a: [i32; 4], b: [i32; 4]) -> i64 {
    let w = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
    let h = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
    if w <= 0 || h <= 0 {
        0
    } else {
        (w as i64) * (h as i64)
    }
}

/// 光标旁那颗小胶囊（滚轮调线宽的反馈）该落在哪 —— **返回 `[x, y, w, h]`**。
///
/// **AM-0007 修 1 ②**：owner 报「滚轮控制粗细有时候会卡住」，截图里鼠标停在二级条上，
/// 胶囊正好压在二级条上。老实现只处理了"右边界/下边界放不下就翻"，**完全没考虑
/// 主条 / 二级条 / 菜单 / 下拉这些自己画的 UI** —— 于是胶囊既挡控件，
/// 又让人以为"东西卡在那儿了"。
///
/// 判据：先按用户预期试"光标右下 → 右上 → 左下 → 左上"，
/// 再沿光标这一列逐块绕开每个 UI 矩形（贴它的上方 / 下方），最后才是屏幕四角。
/// 取**第一个既不与 UI 相交、又整块在屏内**的落点；全都躲不开就挑交叠面积最小的，
/// 保证"宁可挤，也不出屏、不压控件"。
///
/// 抽成纯函数的原因：这四个摆放各算一次的断言（`bubble_layout_never_covers_ui`）
/// 才可能跑，真机上只能靠眼睛。`mx/my` = 光标（画布坐标），`w/h` = 画布尺寸。
fn bubble_layout(
    mx: i32,
    my: i32,
    tw: i32,
    th: i32,
    w: i32,
    h: i32,
    avoid: &[[i32; 4]],
) -> [i32; 4] {
    /* 胶囊本身不许被压成一条线：宽高各留个下限（文案再短也得看得出是个卡片） */
    let tw = tw.max(40).min((w - 16).max(40));
    let th = th.max(16).min((h - 16).max(16));
    let clamp_x = |x: i32| x.clamp(8, (w - tw - 8).max(8));
    let clamp_y = |y: i32| y.clamp(8, (h - th - 8).max(8));
    let at = |x: i32, y: i32| [clamp_x(x), clamp_y(y), tw, th];

    /* 先按"离光标最近、最不挡视线"的顺序排：右下是常规，翻到左/上依次退让 */
    let mut cands: Vec<[i32; 4]> = vec![
        at(mx + 16, my + 20),
        at(mx + 16, my - th - 20),
        at(mx - tw - 16, my + 20),
        at(mx - tw - 16, my - th - 20),
    ];
    /* 光标可能就停在 UI 里（二级条那 40px 高，斜着挪一格仍然压在条上），
       所以再加一轮"沿这一列绕到每块 UI 的上方 / 下方"。 */
    for r in avoid {
        cands.push(at(mx + 16, r[1] - th - 8));
        cands.push(at(mx + 16, r[1] + r[3] + 8));
        cands.push(at(mx - tw - 16, r[1] - th - 8));
        cands.push(at(mx - tw - 16, r[1] + r[3] + 8));
    }
    /* 兜底：UI 把中间占满了就退到四角（屏幕再小也总有一块空地） */
    cands.push(at(8, 8));
    cands.push(at(w - tw - 8, 8));
    cands.push(at(8, h - th - 8));
    cands.push(at(w - tw - 8, h - th - 8));

    for c in &cands {
        if avoid.iter().all(|r| !overlap4(*c, *r)) {
            return *c;
        }
    }
    /* 全部候选都压着 UI（极端窄屏）：挑交叠面积最小的，至少别整块盖住主条 */
    let mut best = cands[0];
    let mut best_a = i64::MAX;
    for c in cands {
        let a: i64 = avoid.iter().map(|r| overlap_area(c, *r)).sum();
        if a < best_a {
            best_a = a;
            best = c;
        }
    }
    best
}

/// 拼接的纯像素核心：`src` 是整屏 **BGRA** 缓冲，块按 `dir` 排成一张图。
///
/// · `Vertical`（默认）：先上后下、同行先左后右，一块接一块竖着摞，**空隙不留**；
///   宽度取最宽那块，窄块右侧补全透明。
/// · `Horizontal`（owner ⑥ 的 Tab）：先左后右、同列先上后下，横着排；
///   高度取最高那块，矮块下方补全透明。
///
/// 间距固定 **0**（贴边）；重叠区**不裁** —— 用户框的两块矩形重叠多少就是多少，
/// 按实际矩形直接排布（裁重叠要引入"谁盖谁"的语义，owner 没要求，先不做）。
///
/// 不碰 GDI / 裸指针 —— 好让 `stack_tests` 直接单测像素。
fn stack_blocks(
    src: &[u8],
    cw: i32,
    ch: i32,
    rs: &[[i32; 4]],
    dir: StackDir,
) -> Option<(Vec<u8>, i32, i32)> {
    if cw <= 0 || ch <= 0 || rs.is_empty() {
        return None;
    }
    let mut blocks = rs.to_vec();
    /* 排序键就是"阅读顺序"：纵拼按 y 再按 x；横拼按 x 再按 y。
       用 `sort_by_key` 的二元组而不是稳定排序里的原顺序 —— 调用方传进来的顺序
       可能来自 `c.areas`（用户先框下面再框上面），不能依赖。 */
    match dir {
        StackDir::Vertical => blocks.sort_by_key(|r| (r[1], r[0])),
        StackDir::Horizontal => blocks.sort_by_key(|r| (r[0], r[1])),
    }
    /* 先夹进画布：原地夹完再算总尺寸，否则出界块会把整张图撑大 */
    let mut clipped: Vec<[i32; 4]> = Vec::with_capacity(blocks.len());
    for r in &blocks {
        let x0 = r[0].max(0);
        let y0 = r[1].max(0);
        let bw = r[2].min(cw - x0);
        let bh = r[3].min(ch - y0);
        if bw <= 0 || bh <= 0 {
            continue;
        }
        clipped.push([x0, y0, bw, bh]);
    }
    if clipped.is_empty() {
        return None;
    }
    let (w, h) = match dir {
        StackDir::Vertical => (
            clipped.iter().map(|r| r[2]).max().unwrap_or(0),
            clipped.iter().map(|r| r[3]).sum(),
        ),
        StackDir::Horizontal => (
            clipped.iter().map(|r| r[2]).sum(),
            clipped.iter().map(|r| r[3]).max().unwrap_or(0),
        ),
    };
    if w <= 0 || h <= 0 {
        return None;
    }
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    let (mut ox, mut oy) = (0i32, 0i32);
    for r in &clipped {
        let (x0, y0, bw, bh) = (r[0], r[1], r[2], r[3]);
        for yy in 0..bh as usize {
            let so = ((y0 as usize + yy) * (cw as usize) + x0 as usize) * 4;
            let dst = (((oy + yy as i32) as usize) * (w as usize) + ox as usize) * 4;
            let s = &src[so..so + (bw as usize) * 4];
            let d = &mut rgba[dst..dst + (bw as usize) * 4];
            for xx in 0..bw as usize {
                d[xx * 4] = s[xx * 4 + 2];
                d[xx * 4 + 1] = s[xx * 4 + 1];
                d[xx * 4 + 2] = s[xx * 4];
                d[xx * 4 + 3] = 255;
            }
        }
        match dir {
            StackDir::Vertical => oy += bh,
            StackDir::Horizontal => ox += bw,
        }
    }
    Some((rgba, w, h))
}

/// 多框选的**拼接交付**（0.4.24 纵向 / 0.6.12 起带方向）。
/// 坐标取的是 `c.bits`（已压暗 + 已画标注）—— 和单块裁剪同源。
fn crop_png_stack_dir(
    c: &Ctx,
    rs: &[[i32; 4]],
    dir: StackDir,
) -> Option<(Vec<u8>, i32, i32)> {
    let src = unsafe { std::slice::from_raw_parts(c.bits, (c.w as usize) * (c.h as usize) * 4) };
    let (rgba, w, h) = stack_blocks(src, c.w, c.h, rs, dir)?;
    screen::Shot {
        x: 0,
        y: 0,
        w: w as u32,
        h: h as u32,
        rgba,
    }
    .png()
    .ok()
    .map(|png| (png, w, h))
}

/* ---------------- 长截图的纯像素核心（owner ⑤） ----------------

   这一节**不碰 GDI**：给一块缓冲 + 一个矩形，算出 RGBA。理由和 `stack_blocks` 一样 ——
   拼接是对齐问题，只有单测能反复验"同一批行到底接在哪"。 */

/// 从 **BGRA** 缓冲（`Ctx::base` 就是它）里按 `r` 裁一块 **RGBA**。
fn crop_bgra_to_rgba(src: &[u8], cw: i32, ch: i32, r: [i32; 4]) -> Option<(Vec<u8>, i32, i32)> {
    if cw <= 0 || ch <= 0 || r[2] <= 0 || r[3] <= 0 {
        return None;
    }
    let x0 = r[0].max(0);
    let y0 = r[1].max(0);
    let x1 = (r[0] + r[2]).min(cw);
    let y1 = (r[1] + r[3]).min(ch);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (w, h) = (x1 - x0, y1 - y0);
    let need = (cw as usize) * (ch as usize) * 4;
    if src.len() < need {
        return None;
    }
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h as usize {
        let so = ((y0 as usize + y) * (cw as usize) + x0 as usize) * 4;
        let d = &mut out[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
        let s = &src[so..so + (w as usize) * 4];
        for x in 0..w as usize {
            d[x * 4] = s[x * 4 + 2];
            d[x * 4 + 1] = s[x * 4 + 1];
            d[x * 4 + 2] = s[x * 4];
            d[x * 4 + 3] = 255;
        }
    }
    Some((out, w, h))
}

/// 从 **RGBA** 缓冲（`screen::Shot::rgba`）里按 `r` 裁一块（不换序）。
fn crop_rgba(src: &[u8], cw: i32, ch: i32, r: [i32; 4]) -> Option<(Vec<u8>, i32, i32)> {
    if cw <= 0 || ch <= 0 || r[2] <= 0 || r[3] <= 0 {
        return None;
    }
    let x0 = r[0].max(0);
    let y0 = r[1].max(0);
    let x1 = (r[0] + r[2]).min(cw);
    let y1 = (r[1] + r[3]).min(ch);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (w, h) = (x1 - x0, y1 - y0);
    if src.len() < (cw as usize) * (ch as usize) * 4 {
        return None;
    }
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h as usize {
        let so = ((y0 as usize + y) * (cw as usize) + x0 as usize) * 4;
        let dl = y * (w as usize) * 4;
        out[dl..dl + (w as usize) * 4].copy_from_slice(&src[so..so + (w as usize) * 4]);
    }
    Some((out, w, h))
}

/// 行签名分几段（装满 64 bit）：每段 8 bit，存"这一段像素的通道均值"。
///
/// 段数是个取舍：段多 → 更能分辨内容，但对"局部抗锯齿"更敏感；段少 → 更抗噪，
/// 但更容易把不同的行抹成同一个签名。8 段在 2560 宽的帧上是每段 320px，
/// 抗锯齿那点差异（真机 5.4% 的像素）落到段均值的 8 bit 上只动 ≤2。
const ROW_SIG_SEG: i32 = 8;

/// 行签名比较的容差：**每一段**均值的允许偏差（0..=255 的字节量纲）。
///
/// **为什么不能是 0（这是长截图最后一处根因）**：浏览器滚动会**重新渲染**，同一行
/// 内容在两次抓帧之间必然有几个字节的抗锯齿 / 子像素 / 滚动条边缘差异。真机实测
/// （独立于本代码的平移相关分析）：页面向上滚 126 行时 **95% 的像素逐字节相同、
/// 5.4% 不同**（差异 24626 / 458280）。老实现是逐字节哈希 + 逐字节 `memcmp` ——
/// 一行里只要有一个字节不同，这一行就算"不匹配"，于是真实位移那一组对齐里几百行
/// 各差几个字节 → **签名全线不等 → 候选池直接是空的**，日志表现就是
/// `cands=0 why=nooverlap`（"页面滚了、洞也读到了、但永远拼不上"）。
///
/// `6` 的依据：抗锯齿只影响段内少数像素，落到"段内 8 bit 均值"上通常只动 ≤2；
/// 给 6 留 3 倍余量，同时仍然分得开"相邻一整行/一整段文字"的明暗差。再往上调
/// 会让周期内容与相邻段落更容易互相冒充（多拼），往下调就回到抗不住抗锯齿。
///
/// ⚠️ 当前口径要求 **100% 的行签名都匹配**（不许有"几行例外"）。真机上如果仍有
/// 零星 nooverlap，下一步才是"允许 ≤5% 的行不匹配"，本轮刻意不做 —— 先把"签名
/// 够不够"这件事单独看清，别把两个变量一起动。
const ROW_SIG_TOL: i32 = 4;

/// 一行像素的**抗锯齿容差签名**：8 段，每段取段内 R 通道（字节 0）的均值，
/// 打包进 u64（第 i 段占 `i*8` 位）。
///
/// **为什么用 R 通道（字节 0）而不是别的**：`px` 是平铺的 RGBA（`crop_bgra_to_rgba`
/// 已经把屏幕的 BGRA 换成 RGBA），所以字节 0 = R，一次乘法都不用做，实现最省；
/// R 在真实内容（深色文字 / 彩色块）上和 G、B 一样会随内容变化，抗锯齿的扰动
/// 也同等量级。用 `(R+G+B)/3` 会把"单通道 10 级的一步差"压成 3.3 级，落到 6 的
/// 容差里就分不开了（既有夹具正是用单通道台阶造的行号），所以不取平均。
///
/// **余数 / 窄行**：第 i 段覆盖 `[i*w/8, (i+1)*w/8)`（整数除法），`w` 不是 8 的
/// 倍数时**余下的列并入最后一段**；`w < 8` 时会出现空段（`x1 <= x0`），空段保持
/// 0 —— 单测夹具里有 `w = 4` 的帧，空段不影响比较（两边同样算 0）。
///
/// **为什么不逐字节哈希**（老实现是 FNV-1a 64）：见 `ROW_SIG_TOL`。分段均值把这个
/// 量级的抗锯齿差异抹平，同时保留"这一行从左到右的明暗分布"这个足够的辨识度
/// （8 段 × 256 级 = 2^64 种形态，真实内容上碰撞可忽略）。
///
/// 越界（`y < 0` / 行不完整）返回 0 而不是 panic：调用方已经在入口校验过尺寸，
/// 这里只是把"程序性错误"降级成"这行谁都不像"，绝不 panic 掉整场长截图。
fn row_sig(px: &[u8], y: i32, w: i32) -> u64 {
    if w <= 0 || y < 0 {
        return 0;
    }
    let stride = (w as usize) * 4;
    let off = (y as usize) * stride;
    if off + stride > px.len() {
        return 0;
    }
    let row = &px[off..off + stride];
    let mut sig: u64 = 0;
    for i in 0..ROW_SIG_SEG {
        /* 整数除法定义段边界：`i*w/8` 与 `(i+1)*w/8`，余数列自然落进最后一段。
           **每段强制至少 1 像素**：`w < 8`（小选区 / 单测的 W=4）时整数除法会把
           大多数段算成空段，`continue` 之后那些段恒为 0 —— 于是**所有行的签名都是
           0**，容差比较认为"任何两行都一样"，重叠检测会对毫不相干的两帧点头
           （`b4_long_failed_stitch_keeps_the_accumulated_image` 就是这么红的）。
           宁可让窄行的若干段重复采样同一个像素，也不能让签名退化成常量。 */
        let x0 = ((i * w) / ROW_SIG_SEG).min(w - 1);
        let x1 = (((i + 1) * w) / ROW_SIG_SEG).max(x0 + 1).min(w);
        let mut sum: u32 = 0;
        for x in x0..x1 {
            sum += u32::from(row[(x as usize) * 4]);
        }
        let avg = sum / (x1 - x0) as u32;
        sig |= u64::from(avg.min(255)) << ((i as u32) * 8);
    }
    sig
}

/// 两个行签名是否"够像"：**8 段逐段**比较，每段差都不许超过 `ROW_SIG_TOL`。
///
/// 为什么逐段而不是比总均值："左边一片深、右边一片浅"和"左边浅、右边深"的总均值
/// 可以完全一样，逐段比能把这两种行分开。
fn row_sig_close(sa: u64, sb: u64) -> bool {
    for i in 0..ROW_SIG_SEG {
        let sh = (i as u32) * 8;
        let a = ((sa >> sh) & 0xFF) as i32;
        let b = ((sb >> sh) & 0xFF) as i32;
        if (a - b).abs() > ROW_SIG_TOL {
            return false;
        }
    }
    true
}

/// 两行像素的签名是否"够像"（**索引版**，`w` 必须同时是两边的行宽）。
///
/// 这条取代了老的 `row_equal`（逐字节 `memcmp`）。**逐字节语义已从算法里删掉**：
/// 真实滚动的抗锯齿差异会让逐字节比较恒假，那正是"永远拼不上"的根因；需要精确
/// 比较整块字节的地方（如 `long_tail_equal` 那份诊断）请直接切片比，不走这条。
///
/// 用途：`stack_overlap_ex` 第 ⑤ 步对前几个候选做**像素级复核**（签名数组先筛、
/// 再回到原始像素复算一遍），与老结构的"指纹筛 + memcmp 复核"一一对应。
fn row_sig_equal(a: &[u8], ai: i32, b: &[u8], bi: i32, w: i32) -> bool {
    if w <= 0 || ai < 0 || bi < 0 {
        return false;
    }
    row_sig_close(row_sig(a, ai, w), row_sig(b, bi, w))
}

/// 重叠判定要求的最小匹配高度（像素行）。
///
/// 为什么必须有下限：几行**看起来一样**的内容在屏幕上随处可见 —— 同一段文字重复、
/// 表格分隔线、大片空白带（行比较换了容差签名之后，这个下限比逐字节时代更重要：
/// 容差让"看起来一样"更容易成立）。老实现"取最大的 k"碰上这类周期性内容会挑到一个
/// **凑巧对齐**的 k，把真实新内容当成重叠吃掉，症状就是 owner 说的
/// "中间显示有时候会显示不正确"。
/// 24 行 ≈ 12px 字号的两行正文：正常滚动几乎不可能凑巧对上这么高。
const LONG_MIN_OVERLAP_ROWS: i32 = 24;

/// 一格滚轮的位移**上限**（像素行）。这是"滚动先验"的上界。
///
/// 依据：我们投给目标窗口的是固定一格（delta = -120）。浏览器/Electron 一格的
/// 默认位移是 80~160px（Chrome 100px / 3 行 × 行高），极端情况（大字号终端、
/// PageDown 语义的控件）不超过 ~400px。**超出一整屏的位移说明这一滚根本没停住，
/// 或者匹配挑错了** —— 两种都不该拼。
const LONG_MAX_STEP_ROWS: i32 = 400;

/// 一格滚轮的位移**下限**（像素行）：软过滤只保留步进 ≥ 它的候选。
///
/// 依据：**20px ≈ 一行正文的最小滚动单位**。低于 20 的候选几乎都是"同一行上下
/// 凑巧对上"（step = 0~19 那一档），留着它们只会让"取最接近期望步进"被这些
/// 假解带偏。
///
/// ⚠️ 这是**启发式边界**，不是物理定律：触控板 / 自定义滚动可以把一格做成
/// 比 20 行更小。那样的页面上，正确解会被这一层滤掉、挑到一个步进更大的自洽解
/// → 结果是**多拼若干行重复内容**（与"少拼"相反的方向）。详见 `stack_overlap`
/// 的 ⚠️ 段。真实位移 20/30 行的夹具（`b4_long_takes_the_step_closest_to_expected`、
/// `b4_long_overlap_four_scenes`）正是按这条下限的边界在跑。
const LONG_MIN_STEP_ROWS: i32 = 20;

/// 在 `[lo, hi]` 里收集**所有**可信的重叠 `k`（最多 `cap` 个，从大到小）。
///
/// **为什么不再"第一个就返回"**（0.6.13 初版的做法）：行匹配天然多解 ——
/// 纯周期内容（等高表格行、横格纸、空网格）里 `k` 会成串成立，谁先被返回
/// 纯看扫描方向。QA 用探针钉住的正是这条：周期 100 行、真实位移 260 时合法解是
/// `{40,140,240,340}`，取最大 340 → 只追加 60 行，**200 行真实内容永久丢失**，
/// 而下一帧的边界仍然自洽、永远修不回来。
/// 所以这里把候选交出去，由 `stack_overlap` 按"步进是否可信"来挑 ——
/// 判据从"最大 k"换成"最可信的步进"。
///
/// `ph` 只覆盖 `prev` 的**尾部** `max_k` 行（`ph[0]` 对应 prev 的第
/// `prev_h - max_k` 行），索引要减掉 `ph_base` —— 长图滚到 5000 行时
/// 这一条把 prev 侧的读量从 196MB 降到 8MB（QA 的 M3）。
fn overlap_candidates(
    prev_h: i32,
    nh: &[u64],
    ph: &[u64],
    ph_base: i32,
    lo: i32,
    hi: i32,
    cap: usize,
) -> Vec<i32> {
    let mut out: Vec<i32> = Vec::with_capacity(16);
    if lo > hi || lo <= 0 || cap == 0 {
        return out;
    }
    for k in (lo..=hi).rev() {
        /* **只比签名（容差）、不在这里回像素复核**：像素级复核留给"最终挑中的
           那一个"（见 `stack_overlap_ex` 第 ⑤ 步）。原因是筛选需要**看全量**候选 ——
           在这里回像素就不得不设一个很小的 cap 才够快，而 cap 一旦截断，
           "步进合理"的候选会被挡在外面（空表格就是：从大到小前 8 个候选的步进
           全在 20~27，离期望 100 很远，一截断就挑错）。
           签名比较是 O(h²) 次 u64 + 8 段比较（800 行 = 64 万次，微秒级），全量扫得起。
           ⚠️ 比较是**容差**的（`row_sig_close`），不再是 `!=`：逐字节相等在真实
           滚动的抗锯齿面前恒假，见 `ROW_SIG_TOL`。 */
        let mut bad = 0i32;
        for d in 0..k {
            if !row_sig_close(nh[d as usize], ph[(prev_h - k + d - ph_base) as usize]) {
                bad += 1;
            }
        }
        /* 坏行容忍**只对大 k 开**：`k > new_h/2` 时允许 ≤10% 的行超出容差，小 k 仍然
           要求全匹配。真机实测（810 行选区、位移 125 行）：k=685 只有 20 行=2.9% 坏
           （全在帧底部，是滚动时还在动的输入框/光标区），而任何错位的 k 坏行都在
           70% 以上 —— 两头差得很远。但「大片空白」那种场景里，`k=157`（真值 150）
           多包含的 7 行真实内容只占 4.5%，若一律放宽到 5% 它就会顶掉真值 →
           所以小 k 必须保持严格，这是"少拼"与"拼错"的分界线。 */
        let lenient = k * 2 > nh.len() as i32;
        let allowed = if lenient { k / 10 } else { 0 };
        if bad <= allowed {
            out.push(k);
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

/// 找"上一张长图的尾部"与"这一帧的头部"重叠了多少行。
///
/// 返回 `k` = `new` 的前 `k` 行与 `prev` 的后 `k` 行**逐行签名相同**（抗锯齿容差，
/// 见 `ROW_SIG_TOL`；不再是逐字节相同 —— 逐字节在真实滚动下恒假）。
/// `None` = 一个候选都没有（滚过头）。
///
/// **为什么误判会"吃掉/重复"内容**（owner：「中间显示有时候会显示不正确」）：
/// 设真实重叠 `k'`、被误判成 `k > k'`，只追加 `frame[k..]` → `frame[k'..k)` 那段
/// 真实内容被当成重叠**丢掉**（图中间断一层）；反过来 `k < k'` 会把一段
/// **重复**拼两遍（同一段出现两次）。两种都不可恢复 —— 下一帧的边界仍然自洽，
/// 后面永远修不回来。诱因是"行匹配天然多解"：长空白带、重复段落、等高表格行。
///
/// **判据：不是"最大的 k"，而是"最可信的步进"**（`step = new_h - k`，即这一滚走了多少行）：
/// ① 收**全部**合法候选（`lo..=max_k`，只比指纹）；
/// ② **软过滤**：只留 `step ∈ [LONG_MIN_STEP_ROWS, LONG_MAX_STEP_ROWS]` 的候选；
/// ③ 过滤后为空 → 先判「**整帧没动**」（`new` 与 `prev` 尾部逐行全等 → 返回 `new_h`，
///    `long_append` 会以 `add == 0` 拒掉并报"没有新内容"），否则**退回全部候选**
///    （小位移 / 某应用一格滚得特别多，不许因为过滤而丢帧）；
/// ④ 在留下的候选里取 `|step - expected|` 最小的，并列取**更大的 k**（重叠更多 = 更保守）。
/// `expected` = 上一滚学到的步进（`Ctx::long_step`），没有就用 `LONG_DEFAULT_STEP_ROWS`。
/// ⑤ **永不拒绝**：只给一个解。理由见下。
///
/// **为什么"永不拒绝"**（0.6.13 v2 的定案，两条实测依据）：
/// - 车轮已经投出去了，页面**已经滚过去**。此时拒绝 → `long_shot` 停在旧位置，
///   下一滚的真实重叠变成 `fh - 2d`，中间照样丢一截 —— 拒绝只是把丢内容推迟一格；
/// - 而"学到步进"只能来自**成功**的拼接：首滚被拒 → `expected` 永远为空 →
///   周期页面**永久拒绝**（用户滚一下报一次错，没有任何动作能恢复）。
///
/// ⚠️ **已知残留（两个方向都要知道，别只记一个）**：
/// - **少拼**：画面像素周期自相似 + 本场从没出现过"唯一候选"时，`expected` 一直是
///   默认值，与真实步进差多少就少拼多少行。因为缺的那段与已有段像素**逐字节相同**，
///   现象是「**图比实际短若干行 / 短一个周期**」，不是乱码。少拼比多拼（中间出现
///   重复块）观感好，所以这里**故意偏向小步进**（默认 100 偏保守）—— 别把默认值
///   往上调成 200，那会把性质静默翻成"偏向多拼"。
/// - **多拼**：真实位移 < `LONG_MIN_STEP_ROWS`（20 行，触控板/自定义滚动可能有）
///   且画面像素周期自相似时，软过滤会把正确解滤掉、挑一个步进更大的自洽解 →
///   中间**多出一段重复**。
/// 两种都只在"像素周期性重复"的页面上才谈得上，而那种页面上不同的解在像素上
/// 本来就等价 —— 没有任何算法能从单帧像素里分出真假。
fn stack_overlap_ex(
    prev: &[u8],
    prev_h: i32,
    new: &[u8],
    new_h: i32,
    w: i32,
    expected: Option<i32>,
) -> Option<(i32, usize)> {
    if prev_h <= 0 || new_h <= 0 || w <= 0 {
        return None;
    }
    let stride = (w as usize) * 4;
    if prev.len() < (prev_h as usize) * stride || new.len() < (new_h as usize) * stride {
        return None;
    }
    let max_k = prev_h.min(new_h);
    /* 下限取「24 行」与「半帧」的**较小者**：短帧（真实里的小选区、单测的 10 行）
       本来就不可能凑出 24 行，硬卡 24 会让长截图在小选区上直接不可用。
       半帧这一刀是"匹配段不许比帧本身还长"的自然收口。 */
    let lo = LONG_MIN_OVERLAP_ROWS.min(new_h / 2).max(1);
    if max_k < lo {
        return None;
    }
    /* 签名只算**用得到的那部分**：`nh` 是 new 的前 `max_k` 行，`ph` 是 prev 的尾部
       `max_k` 行。长图越长这一条省得越多 —— 每滚只读尾部那几个候选窗口，不是整张长图。
       **复杂度：单滚 O(new_h·w + new_h²)，与长图总高 prev_h 无关**。
       两个数组存的是**容差签名**（`row_sig`：8 段 × 8 bit 的段均值），不是老那种
       逐字节哈希 —— 为什么必须换掉，见 `ROW_SIG_TOL` 那段（真机 `cands=0` 的根因）。 */
    let ph_base = prev_h - max_k;
    let nh: Vec<u64> = (0..max_k).map(|y| row_sig(new, y, w)).collect();
    let ph: Vec<u64> = (ph_base..prev_h).map(|y| row_sig(prev, y, w)).collect();

    /* ① **整帧没动**：无条件前置判（必须在收候选之前）。
       到底时（滚轮不生效 / 焦点不在可滚动的地方）帧与长图尾部**逐行相同**。
       若不在这里拦住，所有 k 都成立，会挑出一个"步进≈期望值"的解，于是
       **每滚一次追加一条重复带**、而且永远报不出"到底" —— 这条坏路径
       **每个用户每次长截图都会走到**（最后总会滚到底）。
       代价：画面"真的滚了整数个周期"极少见（竖直像素周期整除滚动步长，
       空网格 / 横格纸），这类页面会被判成"没有新内容"、长截图不适用。
       两者不对称，所以取"宁可不拼"：伪造内容不可恢复，不可用只是不好用。
       返回值里候选数报 0 —— "没进入候选阶段"，上层据此也不会去学步进。
       ⚠️ **换成容差之后这条守卫比老实现更松**：老实现要求"逐字节完全相同"，
       现在只要求"每一行签名都在容差内"。于是"同一屏但重渲染过（插入符闪一下、
       子像素位移一个像素、滚动条边缘变了）"也会被判成"整帧没动"，返回
       `Some((new_h, 0))` → 上层报"画面没有变化：已经到底，或这块内容纵向重复"。
       这个 trade-off 是**故意接受**的：两个方向不对称 ——
       - 判"滚了"（照拼）而其实没滚：每滚一次伪造一条重复带，不可恢复；
       - 判"没滚"（不拼）而其实滚了一点点：用户再滚一格就恢复了（多滚一格的
         位移仍落在 `LONG_MAX_STEP_ROWS` 里），最坏是"这一下不生效"的一句提示。
       所以宁可少拼一格，也不伪造重复带。 */
    if new_h <= prev_h {
        let identical = (0..new_h).all(|d| row_sig_close(nh[d as usize], ph[d as usize]));
        if identical {
            return Some((new_h, 0));
        }
    }

    /* ② 收全部合法候选（签名层，容差比较） */
    let cands = overlap_candidates(prev_h, &nh, &ph, ph_base, lo, max_k, LONG_OVERLAP_CAP);
    if cands.is_empty() {
        return None;
    }
    let n_cands = cands.len();

    /* ③ 软过滤：步进必须落在物理区间里；滤空了就退回全部候选（不许因过滤丢帧） */
    let in_range = |k: i32| {
        let step = new_h - k;
        step >= LONG_MIN_STEP_ROWS && step <= LONG_MAX_STEP_ROWS
    };
    let mut pool: Vec<i32> = cands.iter().copied().filter(|&k| in_range(k)).collect();
    if pool.is_empty() {
        pool = cands.clone();
    }

    /* ④ 取步进最接近期望值的，并列取更大的 k */
    let want = expected.unwrap_or(LONG_DEFAULT_STEP_ROWS);
    pool.sort_by_key(|&k| ((new_h - k - want).abs(), -k));

    /* ⑤ **像素级复核**（只对排在前面的几个做）：签名数组是对"用得到的那部分"
       预先算好的，这一步回到原始像素、按行重算签名再比一遍。
       它防的不是"签名碰撞"（8 段 × 256 级的碰撞概率可忽略），而是**索引算错**
       这一类程序性错误（`ph_base` / `prev_h - k` 的口径一旦写歪，预计算数组和
       真实像素就会错位，而"拼错一整段不可恢复"）。
       ⚠️ 复核用的仍是容差判据（`row_sig_equal`），**不是**逐字节 —— 老实现在这里
       做 memcmp，那正是真机 `cands=0` 的死因（真假重叠只差 5.4% 像素）。 */
    for &k in pool.iter().take(4) {
        /* 口径与 `overlap_candidates` 一致：`k > new_h/2` 时允许 ≤10% 坏行，
           小 k 严格全匹配（理由见那里的注释：小 k 放宽会顶掉大片空白场景的真值）。 */
        let bad = (0..k)
            .filter(|&d| !row_sig_equal(new, d, prev, prev_h - k + d, w))
            .count();
        let allowed = if k * 2 > new_h { k as usize / 10 } else { 0 };
        if bad <= allowed {
            return Some((k, n_cands));
        }
    }
    None
}

/// `stack_overlap_ex` 的薄壳：只要 `k`。
///
/// 单测与调用方绝大多数只关心"重叠多少行"，候选个数（判断"唯一解"用）单独从
/// `_ex` 拿 —— 这样既不用给每个调用点都塞一个元组，也不用把"学习步进"的条件
/// 藏在 `stack_overlap` 里。
///
/// 生产代码只走 `stack_overlap_ex`（它要候选个数），所以正式构建里这个壳"没人用"；
/// 但单测全用它（断言更短），故只在非 test 构建下免警告。
#[cfg_attr(not(test), allow(dead_code))]
fn stack_overlap(
    prev: &[u8],
    prev_h: i32,
    new: &[u8],
    new_h: i32,
    w: i32,
    expected: Option<i32>,
) -> Option<i32> {
    stack_overlap_ex(prev, prev_h, new, new_h, w, expected).map(|(k, _)| k)
}

/// 把 `new` 的第 `k..` 行追加到长图后面。
///
/// **所有权移进来**（`cur` by value）：`cur.px` 不再被复制一遍去拼新 `Vec`。
/// 返回值也把 `LongShot` 还回去；**失败时用 `Err(cur)` 把累计像素原样退回**，
/// 调用方必须放回 `self.long_shot` —— 那是用户滚了半天攒下来的结果，
/// 任何一条失败路径吞掉都等于丢数据。
///
/// 代价说明（别以为这就"零拷贝"了）：累计缓冲还是要 `extend_from_slice` 扩容一次
/// （`Vec` 连续布局的固有代价）。本函数省掉的是**另外**那份
/// `with_capacity + extend(&cur.px)` 的全量拷贝；要做到真正零拷贝得换成
/// 分段缓冲（`Vec<Vec<u8>>`），那会牵动 `LongShot::px` 的整个模型，本轮不做。
fn long_append(
    cur: LongShot,
    frame: &[u8],
    frame_h: i32,
    k: i32,
) -> Result<LongShot, LongShot> {
    let w = cur.w;
    let add = frame_h - k;
    let stride = (w as usize) * 4;
    if add <= 0
        || w <= 0
        || cur.h + add > LONG_MAX_H
        || frame.len() < (frame_h as usize) * stride
    {
        return Err(cur);
    }
    let mut px = cur.px;
    let from = (k as usize) * stride;
    let to = (frame_h as usize) * stride;
    px.extend_from_slice(&frame[from..to]);
    Ok(LongShot {
        px,
        w,
        h: cur.h + add,
    })
}

/// `frame` 的前 `fh` 行，与长图 `cur` 的**尾部** `fh` 行是否逐字节相同（两边都是 RGBA）。
///
/// **只给诊断用**（`long_accept_frame` 的 `[long] accept` 埋点），不参与任何判定：
/// 它复刻的是 `stack_overlap_ex` 里"整帧没动"那条前置判的**结论**，用来在日志上
/// 和 `long_frame_same_as_base` 并排对照。
///
/// 为什么不逐行调 `row_sig_equal`：`cur` 已经是 `long_accept_frame` 里 `take()` 出来的
/// 局部变量，尾部 `fh` 行在它里面是**连续**的（`px` 是按行平铺的 RGBA），一次切片
/// 比较就能取代 `fh` 次签名计算 —— 而且这份诊断要的是"**一个字节都没变**"这个更严
/// 的事实，不是"签名在容差内"，两者口径不同（见下面那条 ⚠️）。
/// 长度不够时返回 `false`（"没得比"不是"相同"）。
///
/// ⚠️ **这份诊断现在比算法更严，别再用它反推结论**：`stack_overlap_ex` 的"整帧没动"
/// 守卫已经换成**容差签名**（`ROW_SIG_TOL`），而这里仍然是逐字节比较。所以日志里
/// 出现 `same_tail=0` 但同时 `why=identical`（`add == 0`）是**正常**的 ——
/// 意思是"重渲染过、逐字节不同，但每行签名都在容差内，判成没滚"。
/// 反过来 `same_tail=1`（逐字节全同）必然推出守卫也会拦（容差包含相等）。
/// 差分改动前的那批日志时，这条尤其容易看错：那时的 `same_tail=0` 意味着"真的不是
/// 同一屏"，现在的 `same_tail=0` 不再有这个含义。
///
/// `cur_h < fh`（请求帧比已拼的长图还高）时直接 `false`：那种情况下长图**没有**
/// 一段 `fh` 行的尾部可比，`long_append` 只会在 `add > 0` 那一支上拼，不该被
/// 这份诊断说成"帧 == 尾部"。这一情形由日志里的 `prev_h` / `fh` 两个数直接看出来。
///
/// ⚠️ `w` 必须同时是 `frame` 的**行宽**（调用方传 `cur.w`）。这一条由
/// `long_scroll` 的"宽高必须等于取样矩形"校验兜着（`fw != need_w` 直接返回），
/// 所以生产路径上恒成立；若哪天放宽那条校验，这里的切片口径会跟着失效。
fn long_tail_equal(cur: &[u8], cur_h: i32, frame: &[u8], fh: i32, w: i32) -> bool {
    if w <= 0 || fh <= 0 || cur_h < fh {
        return false;
    }
    let stride = (w as usize) * 4;
    let tail = (fh as usize) * stride;
    let off = ((cur_h - fh) as usize) * stride;
    if cur.len() < off + tail || frame.len() < tail {
        return false;
    }
    cur[off..off + tail] == frame[..tail]
}

/* ---------------- 长截图（owner ⑤） ----------------

   **最小可用版的四条边界，先说清楚**（做不到的不假装做到）：
   ① 只支持**纵向**：横向长图不在这次范围内；
   ② 只认**鼠标滚轮**：不模拟滚动条拖动、不模拟 PageDown；
   ③ 每帧之间**必须有重叠**：整屏滚过去（重叠 0 行）就停 —— 这是"内容重合匹配"
      这个算法的物理前提，不是偷懒；
   ④ 长截图期间**标注不参与交付**：拼的是抓到的屏幕像素，不是 `c.bits` 上画的东西。
      要标注请在结束后（Esc 之后）再画。

   为什么缓冲单独放（`Ctx::long_shot`）而**不改** `base` / `bits` 的尺寸模型：
   画布是整屏一块定死的 2560×1600，动它等于把 `fill_base` / `present` /
   `UpdateLayeredWindow` 整条渲染链重写一遍。长图只在**交付那一刻**才需要
   一整块连续像素，所以它单独存一份，渲染链一个字没动。 */

impl Ctx {
    /// 进入长截图（owner ⑤：「更多 → 长截图」）。
    fn enter_long(&mut self) {
        if self.long_on {
            return;
        }
        let Some(sel) = self.sel else {
            self.show_notice("先框选一块区域，再点「长截图」".into());
            return;
        };
        if sel[2] < 8 || sel[3] < 8 {
            self.show_notice("选区太小：长截图至少要 8×8".into());
            return;
        }
        /* 第一帧取**冻结帧**（`base`，未压暗）—— 与 `bits` 取像素相比，
           这里要的是"屏幕原样"，而 `bits` 上是压暗 + 标注的合成结果。 */
        let Some((px, w, h)) = crop_bgra_to_rgba(&self.base, self.w, self.h, sel) else {
            self.show_notice("这块区域取不到像素：换一块再试".into());
            return;
        };
        self.long_shot = Some(LongShot { px, w, h });
        /* 取样矩形**定死**在进入这一刻：之后每帧都按它裁，宽度/高度一致才可能对齐 */
        self.long_rect = [sel[0], sel[1], w, h];
        /* 新的一场长截图，**步进历史清零**：上一场那个"一格走了多少行"是别的
           选区、可能还是别的窗口的，留着会拿错先验去卡这一场的第一滚。 */
        self.long_step = None;
        self.long_on = true;
        /* 新的一场：上一场撞过上限的那句提示不许带过来 */
        self.long_capped = false;
        /* 记一次**真实光标位置**：注入滚轮要把光标搬到选区中心（Chromium 只认
           `GetCursorPos` 问出来的那个点），整场结束在 `long_cursor_restore` 里还回去。
           **只在这里记一次**，不是每滚一次记一次 —— 见 `long_scroll_target` 的 ⑤。 */
        let mut pt = PointI { x: 0, y: 0 };
        self.long_cursor_prev = if unsafe { GetCursorPos(&mut pt) } != 0 {
            Some([pt.x, pt.y])
        } else {
            None
        };
        /* 回声计数是**一场累计**（见 `long_echo_n`）：新的一场从头记。
           唯一的归零点就在这儿 —— 不放在每滚之后，那个已经被证明做不到。 */
        self.long_echo_n = 0;
        /* owner：「打开长截图后不可再截取多个不一样的窗口」——
           多块集合同步收敛成这一块，新框选在 `on_mouse` 里被拒（见那里的长截图分支）。 */
        self.areas = vec![sel];
        self.tool = Tool::Select;
        /* 提示里**不再**说"会闪一下"（0.6.12 那句是承认闪烁，owner 不接受）。
           0.6.17 起滚的是**用户自己的滚轮**：覆盖层把鼠标整块让给底下窗口
           （`WS_EX_TRANSPARENT`），框里露的是真页面（洞），没有任何遮挡与跳变。 */
        self.show_notice("长截图中：用滚轮向下滚，框里就是真页面，Esc 结束".into());
        /* **最后一步**才起手动滚动层：上面任何一条 early return 都不该让鼠标穿透 */
        self.long_live_start();
    }

    /// 结束长截图模式（Esc / 交付前）。**不清 `long_shot`** ——
    /// 那是用户滚了半天攒下来的结果，Esc 只是"不滚了"，不是"不要了"。
    fn exit_long(&mut self) {
        if !self.long_on {
            /* 防御：只剩穿透样式还挂着也必须撤（否则整个截图界面点不动，
               而 `long_on` 已经是 false 就再也没有第二次机会撤它）。 */
            self.long_live_stop();
            return;
        }
        self.long_on = false;
        /* ★ **先撤穿透样式，再动画面**：`WS_EX_TRANSPARENT` 是 B 方案的门闩，
           漏摘的话用户退出长截图后发现工具栏/选区全都点不动（Esc 还能用，
           因为键盘分支不看鼠标）—— 那是"截图界面卡死"，只能杀进程。
           必须排在最前面：下面的 `long_hole_close()` 会 `render()` 一帧，
           那一帧要在"鼠标已经能点"的前提下上屏。 */
        self.long_live_stop();
        /* ★ 收尾必须填洞（0.6.15）：洞是一个**状态**（见 `long_hole`），成功接帧之后
           它会一直开着 —— 不在这里收掉的话，用户按 Esc 结束长截图后选区里仍是那块
           "透明的洞"：鼠标点下去直接穿透到底下窗口，截图界面也点不动了。
           只有真开着才 render（`long_hole_close` 会重画一帧），不影响没有洞的路径。 */
        if self.long_hole.is_some() {
            self.long_hole_close();
        }
        /* 光标还回去：注入期间它被搬到过选区中心，不还的话用户退出后鼠标在屏幕中间 */
        self.long_cursor_restore();
        self.show_notice("长截图结束：可以复制 / 保存 / 贴图".into());
    }

    /// 把进入长截图前那个光标位置还回去（`exit_long` / `drop_long` 一共用）。
    ///
    /// **成对纪律**：`enter_long` 记了就一定要还，否则用户退出截图后发现鼠标
    /// 被永久搬到了选区中心。`take()` 取走即清空 —— "还过就不许再还"：
    /// 还两次等于把光标又传送回一个过期的位置（用户中途自己挪过鼠标的话，
    /// 第二下就是明抢）。
    ///
    /// 取不到（`GetCursorPos` 当时失败 / 本来就没进过长截图）就什么都不做 ——
    /// 这种情况下**不能**瞎搬，光标可能正停在用户要用的地方。
    fn long_cursor_restore(&mut self) {
        let Some([x, y]) = self.long_cursor_prev.take() else {
            return;
        };
        unsafe { SetCursorPos(x, y) };
    }

    /* ================= 长截图 · 手动滚动（0.6.17 "B 方案"） =================

       **为什么把注入整条撤掉**：`long_scroll_target`（搬光标 + `SendInput`）在真机上
       被证伪 —— 覆盖层持有焦点时，注入的滚轮**一条都到不了**底下那个窗口。
       前台锁让"程序化激活对方"这条路全走死了（`SetForegroundWindow` /
       `AttachThreadInput` / Alt 破解，三次真机实测页面一格不动），
       而把覆盖层藏起来虽然能让出焦点，代价是每滚一次闪一下（owner 明确不接受）。

       B 方案把"谁来滚"交回给用户：覆盖层在长截图期间挂 `WS_EX_TRANSPARENT`，
       鼠标消息**整块**让给底下那个窗口 —— 用户滚的就是真页面，框里看到的也是
       真页面（洞 + 穿透），我们只在后台按 `LONG_LIVE_MS` 抓帧、拼图。

       **三件必须成对的收尾**（漏一条的症状都很隐蔽）：
       ① `WS_EX_TRANSPARENT` 挂上/摘下 —— 只挂不摘 = 截图界面从此点不动
          （Esc 还能用，因为 `wnd_proc` 的键盘分支不看鼠标），用户只会说"卡死了"；
       ② 抓帧定时器起/停 —— 只起不停 = 退出截图后每秒 9 次整屏 `BitBlt`；
       ③ `long_live_prev` 清空 —— 不清 = 下一场拿上一场的画面当"上一拍"。
     */

    /// 进入"手动滚动"层：把鼠标让给底下窗口，起抓帧定时器。
    ///
    /// **刻意不动前台**：覆盖层自己继续持有焦点反而更省事 —— Esc / Ctrl+C / Ctrl+S
    /// 全都不用改（`WM_KEYDOWN` 照旧投给我们）。真机对照（`tools/_fg_handoff_probe.py`）
    /// 测了三种姿势，**只要挂了 `WS_EX_TRANSPARENT`，滚轮就会落到光标底下那个窗口**，
    /// 与焦点在谁身上无关（Windows「悬停即滚动」默认开着）。
    #[cfg(not(test))]
    fn long_live_start(&mut self) {
        if self.long_live {
            return;
        }
        if self.long_rect[2] <= 0 || self.long_rect[3] <= 0 {
            return;
        }
        self.long_live = true;
        self.long_live_prev = None;
        self.long_miss = 0;
        self.long_maxh_told = false;
        self.long_render_at = None;
        /* ① 打洞：选区里露出底下窗口的实时画面。洞是一个**状态**，
           之后每次 `render()` 末尾都会补回来（见 `Ctx::long_hole`）。 */
        self.long_hole_open();
        /* ② 鼠标让出去 + 起定时器 */
        let cur = CUR.load(std::sync::atomic::Ordering::SeqCst);
        if cur != 0 {
            unsafe {
                let ex = GetWindowLongW(cur, GWL_EXSTYLE) as u32;
                SetWindowLongW(cur, GWL_EXSTYLE, (ex | WS_EX_TRANSPARENT) as isize);
                SetTimer(cur, LONG_TIMER, LONG_LIVE_MS, 0);
            }
        }
        /* ③ 把**按键**独吞（滚轮与移动放行）。没有这一步，用户随便点一下鼠标就把前台
           交给了底下那个窗口 —— 之后的 Esc / Ctrl+S 全部投给别人（真机两轮"卡死"）。 */
        unsafe { long_hook_on() };
    }

    /// 退出"手动滚动"层：摘穿透样式、停定时器。**长图一概不动**（那是用户的成果）。
    #[cfg(not(test))]
    fn long_live_stop(&mut self) {
        if !self.long_live {
            return;
        }
        self.long_live = false;
        self.long_live_prev = None;
        self.long_miss = 0;
        self.long_maxh_told = false;
        /* **先摘鼠标钩子**（比摘样式更急）：钩子留在系统里 = 全系统的鼠标按键都
           被我们吞掉，用户连别的软件都点不动 —— 那是比"截图界面点不动"严重得多的
           故障。摘它是幂等的，任何收尾路径都可以重复调。 */
        unsafe { long_hook_off() };
        let cur = CUR.load(std::sync::atomic::Ordering::SeqCst);
        if cur != 0 {
            unsafe {
                KillTimer(cur, LONG_TIMER);
                let ex = GetWindowLongW(cur, GWL_EXSTYLE) as u32;
                SetWindowLongW(cur, GWL_EXSTYLE, (ex & !WS_EX_TRANSPARENT) as isize);
                /* **把前台收回来**（两级都试）：长截图期间用户点一下鼠标，前台就
                   归底下那个窗口了；不收回来的话用户按 Esc 退出后 Ctrl+C / 工具栏
                   快捷键仍然打不到我们，等于"退出了但还是卡死"。理由与成对纪律
                   见 `force_foreground`。 */
                force_foreground(cur);
            }
        }
    }

    #[cfg(test)]
    fn long_live_start(&mut self) {
        self.long_live = true;
        self.long_live_prev = None;
        self.long_miss = 0;
        self.long_maxh_told = false;
        self.long_render_at = None;
    }

    #[cfg(test)]
    fn long_live_stop(&mut self) {
        self.long_live = false;
        self.long_live_prev = None;
        self.long_miss = 0;
        self.long_maxh_told = false;
    }

    /// 定时器到点：抓一帧，变了就试着拼上去。**每 `LONG_LIVE_MS` 跑一次。**
    ///
    /// 判定顺序（每一步都是为了少干活，不是为了"更准"）：
    /// ① 与上一拍逐行采样比（`long_row_diffs`）：**没变就直接返回** ——
    ///    静止时每秒省下 9 次 O(h·w) 的重叠搜索；插入符闪一下这种量级的变化
    ///    也过不了采样阈值，不会白拼一条重复带。
    /// ② 与 `base` 里那块逐字节相同 → 没有新内容（和 `long_grab_changed` 同一把尺子）。
    /// ③ 纯色帧不进拼接（理由见 `long_accept_frame` 的 `Blank` 分支）。
    /// ④ 其余交给 `long_accept_frame_ex(quiet)`：拼上就刷新进度，拼不上**不弹提示** ——
    ///    手滚过程中必然有一半的帧是"滚到一半"的中间态，每帧弹一句就是刷屏。
    ///
    /// **为什么不等"停稳"再收**（与注入版的 `long_grab_stable` 刻意不同）：
    /// 手滚是连续的，等停稳意味着把一整段滚动攒到最后一帧才拼，位移可能远超
    /// `LONG_MAX_STEP_ROWS`，而那时重叠检测会在多个自洽解里挑错一个 —— 那是
    /// "中间内容不正确"的根，不是小毛病。逐拍小步拼接时重叠有 700 多行，
    /// 解唯一，反而最稳。中间态若被重采样糊掉，重叠检测会判 `nooverlap` 静默跳过，
    /// 下一拍带着稍大的位移再拼 —— 自愈，不会拼错。
    #[cfg(not(test))]
    fn long_live_tick(&mut self) {
        if !self.long_live || !self.long_on {
            return;
        }
        let cur = CUR.load(std::sync::atomic::Ordering::SeqCst);
        /* ★★ **Esc 不靠焦点**（2026-12-03 真机"卡死"的根因，两次复现）。
           长截图期间窗口是穿透的：用户**随便点一下鼠标**，点击就落到下面那个窗口、
           前台当场归对方，此后 `WM_KEYDOWN` 全部投给对方 —— 用户按 Esc 毫无反应、
           工具栏又点不动，观感就是"整个软件卡死了"。
           实测证据：`SendMessageTimeout(WM_NULL)` 返回 1（线程在正常泵消息），
           而 `GetForegroundWindow()` 是 `Chrome_WidgetWin_1` —— **不是死锁，是失焦**。
           所以这里主动轮询物理键状态：`GetAsyncKeyState` 是全局的、与焦点无关，
           而这条路每 `LONG_LIVE_MS` 就跑一次，人感觉不到延迟。
           ⚠️ 必须排在抓帧之前：用户按 Esc 的意思就是"别抓了"。 */
        if esc_key_down() {
            self.exit_long();
            return;
        }
        /* ★ 顺手把前台抢回来（只试**便宜的那一级** `SetForegroundWindow`）：
           成功之后 Esc / Ctrl+C 都落回我们身上，用户点一下鼠标也不会"带走"焦点。
           **不在这里走 `AttachThreadInput` 那一级** —— 它要挂/摘输入队列，
           每秒九次地做会把键盘状态搅乱（Shift 卡住那类症状比失焦更难查）；
           那一级只在收尾（`long_live_stop`）做一次。抢不回来也不影响退出：
           上面那条轮询才是保底。 */
        if cur != 0 && unsafe { GetForegroundWindow() } != cur {
            unsafe { SetForegroundWindow(cur) };
        }
        let (want_w, want_h) = (self.long_rect[2], self.long_rect[3]);
        if want_w <= 0 || want_h <= 0 {
            return;
        }
        let Some((frame, fw, fh)) = self.long_capture_rect_frame() else {
            return;
        };
        /* 尺寸被夹过 = 选区贴出屏幕。拼接按固定矩形逐行对齐，少一行就整段错位，
           干脆这一场不拼（`enter_long` 已经拦过一次，这里防的是拖窗口改变屏幕布局）。 */
        if fw != want_w || fh != want_h {
            return;
        }
        /* ① 与上一拍比。`replace` 是移动不是拷贝：一帧 2.1MB，110ms 一次 clone
           就是 20MB/s 的白拷，而这里只需要"上一张"活到比较结束。 */
        let prev = std::mem::replace(&mut self.long_live_prev, Some(frame));
        if let Some(p) = prev.as_ref() {
            if long_row_diffs(p, self.long_live_prev.as_ref().expect("刚放进去"), fw, fh) == 0 {
                return;
            }
        } else {
            /* ★ **第一拍：重定基**（没有它长截图会永久拼不上）。
               `enter_long` 的长图第一帧是 F1 那一刻的**冻结图**，而用户从按下 F1 到点
               「长截图」之间完全可能已经滚过页面 / 切过窗口 —— 那时 `base` 里那张就和
               真实屏幕对不上了：之后每一帧都只跟"别的帧"有重叠、跟 `base` 一条都对不上，
               重叠检测恒返回 `nooverlap`，滚一百屏也拼不上，而且报的错是"内容重复"。
               所以进入手动模式后的**第一帧一律当新基准**：长图重置成它、步进清空。
               （用户此时本来就还没在长截图里滚过，丢掉冻结帧不损失任何内容。） */
            let Some(frame) = self.long_live_prev.take() else {
                return;
            };
            self.long_live_rebase(&frame, fw, fh);
            self.long_live_prev = Some(frame);
            return;
        }
        /* 决策做完了，把帧取出来自己用（下面要 `&mut self`，不能借着 `self` 的不可变借用） */
        let Some(frame) = self.long_live_prev.take() else {
            return;
        };
        /* ② 帧和 `base` 里那块一样 = 没有新内容（到底 / 只是重绘了一次） */
        if self.long_frame_same_as_base(&frame, fw, fh) {
            self.long_live_prev = Some(frame);
            return;
        }
        /* ③ 纯色帧不进拼接 */
        if frame_is_uniform(&frame, fw, fh) {
            self.long_live_prev = Some(frame);
            return;
        }
        /* **不再额外弹提示**：`long_msg()` 里的「已拼 {h}px」就是进度（`accept`
           成功时自己会 `render()` 一帧），再叠一条顶部横幅只会盖住选区边框。 */
        if self.long_accept_frame_ex(&frame, fh, true) {
            self.long_miss = 0;
        } else {
            /* ★ **撞上限之后不能再走"认输重定基"**（0.6.18 真机抓到）：
               `maxh` 分支已经在 `long_accept_frame_ex` 里 `exit_long()` + 弹了
               「已到 5000px 上限」—— 那一句是这一场的**结论**。可它返回 false，
               于是这里会继续累计 miss；到第 3 帧就 `show_notice("滚太快…")`
               把结论盖掉，而且 2.6s 后就没了（真机上表现为"滚到上限什么提示都没有"）。
               判据用 `long_on`（`exit_long` 已经把它置 false），不新增状态。 */
            if !self.long_on {
                self.long_live_prev = Some(frame);
                return;
            }
            /* ★ **连输三帧就认输重定基**：这一段（用户一甩滚过一屏多的部分）确实
               追不回来了，但**不能让它把后半场全部拖死** —— 基准不前进的话，之后
               每一帧都跟它对不上，症状正是 owner 说的"有些明明滚到了但没进长图"。
               重定基只把基准推到当前画面（长图保留已经拼好的部分），并明确报出
               这次跳过了多少，别让用户以为整段都拼上了。 */
            self.long_miss = self.long_miss.saturating_add(1);
            if self.long_miss >= LONG_MISS_REBASE {
                self.long_miss = 0;
                self.long_live_skip_to(&frame, fw, fh);
                self.show_notice("滚太快：中间有一段没接上，已跳过，后面继续拼".into());
            }
        }
        /* 帧放回去当"上一拍"：下一拍若画面没动就不必再进一次重叠搜索 */
        self.long_live_prev = Some(frame);
    }

    #[cfg(test)]
    fn long_live_tick(&mut self) {}

    /// 长截图期间的**左/右键**：只认工具栏上那 5 格，别处一律不响应。
    ///
    /// 为什么不能走 `on_mouse`：长截图里鼠标被低级鼠标钩子独吞（见 `mouse_hook`），
    /// 窗口根本收不到 `WM_LBUTTONDOWN`，所以这里直接从钩子递来的**屏幕坐标**分派。
    /// 语义上刻意比 `on_mouse` 窄得多：**没有**拖框、没有工具、没有下拉、没有右键删块 ——
    /// owner 的要求原话就是「应该只能滚动才对，其他都不能操作」。
    #[cfg(not(test))]
    fn long_bar_click(&mut self, sx: i32, sy: i32) {
        let (cx, cy) = (sx - self.ox, sy - self.oy);
        let Some(i) = self.bar_hit(cx, cy) else {
            /* 点在别处 = 什么都不做。**绝不能**落成 `Done::cancel()`：那是"取消整个
               截图会话"，用户想点一下选区里的内容就把长图丢了。 */
            return;
        };
        let BarKind::Act(a) = self.bar_item(i) else {
            return; /* 分隔条 /（理论上不会出现的）工具格 */
        };
        match a {
            "copy" => deliver_to(self, "copy"),
            "save" => deliver_to(self, "save"),
            "pin" => deliver_to(self, "peek"),
            "longdone" => self.exit_long(),
            _ => {}
        }
        /* 交付类动作必须让消息循环退出 —— 与 `on_mouse` 结尾同一个理由：
           漏了这一步的症状是"点了复制，画面闪一下然后什么都没发生"。 */
        if self.done.is_some() {
            unsafe { PostQuitMessage(0) };
        }
    }

    /// 长截图期间的**中键 = 直接贴图**（owner：「鼠标中键按下应该贴图才是」）。
    ///
    /// 走的是和主条「贴图」格**完全相同**的交付路径（`deliver_to(self, "peek")`），
    /// 所以长图优先、落点用取样矩形左上角 + 长图自身尺寸这些口径一个字都不用重写。
    #[cfg(not(test))]
    fn long_middle_pin(&mut self) {
        deliver_to(self, "peek");
        unsafe { PostQuitMessage(0) };
    }

    /* 单测里没有钩子、也没有真鼠标：这两个入口在 test 构建里是空壳，
       只为了 `wnd_proc` 的 `WM_APP_LONGCLICK` 分支能编过。 */
    #[cfg(test)]
    fn long_middle_pin(&mut self) {}
    #[cfg(test)]
    fn long_bar_click(&mut self, _sx: i32, _sy: i32) {}

    /// 手动滚动的**第一拍**：把长图与 `base` 一起重定基到"现在屏幕上的这一帧"。
    ///
    /// 为什么必须重定基而不是"信 `enter_long` 那张冻结图"：见 `long_live_tick` ① 那段。
    /// 一句话 —— 冻结图可能已经过期，而基准一旦过期，重叠检测就**永久**失败
    /// （每一帧都只跟别的帧有重叠，跟基准一条都没有）。
    #[cfg(not(test))]
    fn long_live_rebase(&mut self, frame: &[u8], fw: i32, fh: i32) {
        if fw != self.long_rect[2] || fh != self.long_rect[3] {
            return;
        }
        self.long_shot = Some(LongShot {
            px: frame.to_vec(),
            w: fw,
            h: fh,
        });
        self.long_step = None;
        self.long_write_base(frame, fw, fh);
        self.render();
    }

    /// **认输但继续**：把当前这一帧整帧接到长图后面，然后从它重新开始对齐。
    ///
    /// 与 `long_live_rebase` 的区别是**不动已经拼好的部分** —— 那个是"第一拍换基准"，
    /// 这个是"拼丢了一段之后接上去"。混用会直接把用户滚了半天的长图清空。
    ///
    /// 为什么 `k = 0`（整帧都当新内容）而不是再挑一个解：我们已经连续
    /// `LONG_MISS_REBASE` 帧挑不到可信重叠，此时再"猜一个 k"就是伪造内容；
    /// 整帧贴上去至少保证**接缝之后全是真像素**，代价只是接缝处硬切一刀。
    /// 调 `long_append` 而不是自己拼字节：宽度校验、`LONG_MAX_H` 上限、
    /// 原地 `extend_from_slice` 这三条都在它里面，重写一份必然漏一条。
    #[cfg(not(test))]
    fn long_live_skip_to(&mut self, frame: &[u8], fw: i32, fh: i32) {
        if fw != self.long_rect[2] || fh != self.long_rect[3] {
            return;
        }
        if let Some(cur) = self.long_shot.take() {
            match long_append(cur, frame, fh, 0) {
                Ok(ls) => self.long_shot = Some(ls),
                Err(cur) => self.long_shot = Some(cur),
            }
        }
        self.long_step = None;
        self.long_write_base(frame, fw, fh);
        self.render();
    }

    /// 滚一格：把这一滚交给**底下那个窗口**，等它真的停稳，抓一帧，接上去。
    ///
    /// ⚠️ **0.6.17 起这条路降级成兜底**，生产路径是 `long_live_tick`（用户自己滚，
    /// 覆盖层挂 `WS_EX_TRANSPARENT` 把鼠标让出去）。保留它的唯一理由：当目标机器的
    /// 「悬停即滚动」被关掉时（`HKCU\Control Panel\Desktop\MouseWheelRouting` ≠ 2），
    /// 滚轮会按**焦点**投递回我们身上 —— 那时 `wnd_proc` 的 `WM_MOUSEWHEEL` 仍然
    /// 走到这里，靠"隐藏覆盖层 → 让出焦点 → 注入"这一套救回来（会闪一下，但能用）。
    ///
    /// 为什么必须替用户滚（这条兜底路径的由来）：覆盖层是 topmost 且拿着焦点，
    /// 用户滚的滚轮**到不了**底下的浏览器/编辑器（消息全被我们吃掉）。
    ///
    /// 落点用**选区中心**而不是当前光标位置：用户框的就是"这块要往下滚"，
    /// 而光标可能停在工具栏上（按光标投递会滚错对象）。
    /// 0.6.14 起这条落点**真的被搬到光标上了**（`long_scroll_target` 里的
    /// `SetCursorPos`）—— 因为 Chromium 那一族容器只认 `GetCursorPos`。
    ///
    /// ⚠️ **符号约定（QA 0.6.12 验收抓到的真机 bug）**：Windows 的 `WM_MOUSEWHEEL`
    /// 里 **delta < 0 = 滚轮向下**，`wheel_ticks` 原样保留符号，所以
    /// **`ticks < 0` 才是"用户按提示往下滚"这一支**。
    /// 0.6.12 首版这里写成了 `if ticks < 0 { 拒绝 }` —— 症状特别违反直觉：
    /// 往下滚不拼（还弹一句"请向下滚动"），**反着往上滚才拼得上**。
    /// 现在改成只拒绝 `ticks > 0`（向上），并且下面注入的滚轮固定 `-120`（向下），
    /// 两处方向从此同一个口径：**接受向下、拒绝向上**。
    ///
    /// **一次滚轮的完整时序（0.6.13 重做去闪烁，0.6.14 换真注入，0.6.15 修三个根因）**：
    /// ① 打洞（`long_hole_open`）：选区在合成结果上 BGRA 全 0 → 底下窗口的
    ///    实时画面直接透出来，用户看到的是"页面真的在滚"，没有任何遮羞布被拿走的跳变；
    ///    洞由 `long_hole` 这个**状态**维持，`render()` 末尾会补回来；
    /// ② 把滚轮**当作真实输入**注入（`long_scroll_target`，**不挂任何 EX 样式**；
    ///    PostMessage 降为兜底）；
    /// ③ 抓帧直到"连续两帧一样"（`long_grab_stable`）→ 平滑滚动被等到停止；
    /// ④ 收尾：**成功时洞继续留着**（屏幕上一直是实时页面，长图在背后增长 —
    ///    0.6.15 口径），**失败路径一律 `long_hole_close()`** —— 画面绝不能留在
    ///    透明洞上，用户得看见"这一滚没成"之后框里还是那张图。
    fn long_scroll(&mut self, ticks: i32) -> bool {
        if ticks > 0 {
            self.show_notice("长截图只能往下拼：请向下滚动".into());
            return true;
        }
        let (need_w, need_h) = (self.long_rect[2], self.long_rect[3]);
        if need_w <= 0 || need_h <= 0 {
            self.show_notice("长截图的取样区域无效：请退出后重新框选".into());
            return true;
        }
        /* 打洞之后**每一条**分支都必须复原，所以这里用"先取结局、再统一分派"的形状
           （Rust 没有 defer，分散在各个 early return 里漏一条就是屏幕上一个洞）。 */
        self.long_hide_for_capture();
        let grab = self.long_roll_and_grab();
        match grab {
            LongGrab::Frame(frame, fw, fh) => {
                if fw != need_w || fh != need_h {
                    /* 宽**或高**被夹过 = 选区有边贴出屏幕。拼接是按固定取样矩形
                       逐行对齐的，少一行就整段错位 —— 明说，不硬拼。
                       （0.6.12 只校验了宽度，高度被夹短时仍然硬拼过。） */
                    self.long_show_after_capture();
                    self.long_show_after_capture();
                    self.show_notice("选区贴到屏幕边了：长截图要求整块都在屏幕内".into());
                    return true;
                }
                /* 成功路径**不**先 close：`long_accept_frame` 成功时那一次 `render()`
                   只负责刷新提示条/边框，洞会由 `long_hole` 继续维持
                   （屏幕上一直是底下窗口的实时画面，见那个字段的注释）。
                   它拒绝时不会 render，所以这里得补一次 `long_hole_close()` 把洞填回来。 */
                if !self.long_accept_frame(&frame, fh) {
                    self.long_show_after_capture();
                }
            }
            LongGrab::NoScroll => {
                self.long_show_after_capture();
                self.show_notice("这一滚没生效：到底了，或选区里没有能滚动的内容".into());
            }
            LongGrab::Unsettled => {
                self.long_show_after_capture();
                self.show_notice("页面还在滚动：等它停稳再滚一下".into());
            }
            LongGrab::Failed => {
                self.long_show_after_capture();
                self.show_notice("抓帧失败：这次滚轮没生效".into());
            }
            LongGrab::Blank => {
                self.long_show_after_capture();
                /* 纯色帧一律不进拼接：拼上去只会多一段白/黑，而且纯色和长图尾部
                   "到处都能对齐"，对齐器会挑出一个自负的错解（成品看着拼上了，
                   内容全错）。宁可明说"读不到"，让用户换了内容再试。 */
                self.show_notice(
                    "抓到的是一片纯色：这一块可能没有内容，或长截图读不到该窗口".into(),
                );
            }
        }
        /* 抓帧做完了，滚动已经落地 —— 现在才把前台收回覆盖层（理由见 `long_front_restore`）。 */
        self.long_show_after_capture();
        true
    }

    /// 把"抓到的这一帧"接进长图里（**不含抓屏**，所以能单测）。
    ///
    /// 返回是否真的接上了。四种拒绝各给一句人话（都在 `show_notice` 右侧）：
    /// 没挑到可信重叠 / 步进与上一滚差得离谱、位移不合常理、没有新内容（到底）。
    ///
    /// ⚠️ **`long_shot` 用 `take()` 拿走所有权**（不再每滚一次 clone 一整张累计长图，
    /// 5000 行、宽 700 时约 14MB）。所以**每一条失败路径都必须把它放回去** ——
    /// 那是用户滚了半天攒下来的结果，吞掉一条就等于丢数据。
    fn long_accept_frame(&mut self, frame: &[u8], fh: i32) -> bool {
        self.long_accept_frame_ex(frame, fh, false)
    }

    /// `long_accept_frame` 的**静默版**：`quiet = true` 时所有失败分支都不弹提示。
    ///
    /// 只有手动滚动（`long_live_tick`）用它。为什么不复用同一句提示：手滚是连续的，
    /// 每一次滚动会产出好几帧中间态，其中一半必然判 `nooverlap` —— 每帧弹一句
    /// 就是每秒刷九次"这一滚没拼上"，用户只会以为功能坏了。
    /// **判定逻辑一个字都不许分叉**：两个入口共用同一份实现，否则"手动拼"和
    /// "注入拼"迟早会有一套漏改（那正是这种双路径最容易烂掉的地方）。
    fn long_accept_frame_ex(&mut self, frame: &[u8], fh: i32, quiet: bool) -> bool {
        let Some(cur) = self.long_shot.take() else {
            return false;
        };
        let cur_w = cur.w;
        /* ★ 诊断埋点（**只读**，不参与任何判定）：把两条判据的原始结论同时留下。
           ① `same_base` —— `long_grab_changed` 用的那把尺子（帧 vs `base` 取样矩形）；
           ② `same_tail` —— `long_append` 拿到 `add == 0` 所依赖的那件事（帧 vs 长图尾部）。
           真机上出现过 "changed=1（帧≠base）却报「画面没有变化」"的自相矛盾，
           而按代码这两条必然同时成立 / 同时不成立；只有把两边一起打出来才定得了性。
           **这两个局部量除日志外没有任何读者**，删掉它们不影响行为。 */
        let same_base = self.long_frame_same_as_base(frame, cur_w, fh);
        let same_tail = long_tail_equal(&cur.px, cur.h, frame, fh, cur_w);
        /* 失败路径会把 `cur` 整个移进 `long_shot`，先把日志要用的行数摘出来 */
        let prev_h = cur.h;
        let Some((k, n_cands)) = stack_overlap_ex(&cur.px, cur.h, frame, fh, cur.w, self.long_step)
        else {
            self.long_shot = Some(cur);
            /* `k` / `cands` 在这条路上还没有值（没进候选阶段），一律记 0 */
            self.long_log_accept(fh, prev_h, same_base, same_tail, 0, 0, "nooverlap");
            /* 三种原因共用一句：挑不到可信重叠（滚过头 / 到底）、
               步进与上一滚差得离谱（多半是挑错了对齐点，或这一帧还在滚）。 */
            if !quiet {
                self.show_notice("这一滚没拼上：内容重复或还在滚动，再滚一下试试".into());
            }
            return false;
        };
        /* **位移上限校验**：一格滚轮的位移远小于一整屏，所以"新增部分占了九成以上
           画面"在物理上不可能。真出现了就说明挑中的是一个极小的对齐点。
           这种时候**不拼**比拼错好：明说一句，`base` 一个字不动。 */
        if (fh - k) * 10 > fh * 9 {
            self.long_shot = Some(cur);
            self.long_log_accept(fh, prev_h, same_base, same_tail, k, n_cands, "step");
            if !quiet {
                self.show_notice("无法继续：这一滚的位移不合常理（画面几乎全变了）".into());
            }
            return false;
        }
        match long_append(cur, frame, fh, k) {
            Ok(ls) => {
                /* 学到这一滚的位移：下一滚挑对齐点时要靠它把"多解"收敛成一个。
                   **两个前提**（缺一不可）：
                   ① 候选唯一 —— 多解时挑出来的那个可能只是"最像 100"的错解，
                      学进去会把期望值带偏（周期内容上会一路错到底）；
                   ② 步进落在 `[MIN, MAX]` —— "退回全部候选"那条路上唯一解也可能是
                      step < 20 的巧合，学它等于把物理上不可能的值当先验。 */
                let step = fh - k;
                if n_cands == 1 && step >= LONG_MIN_STEP_ROWS && step <= LONG_MAX_STEP_ROWS {
                    self.long_step = Some(step);
                }
                self.long_shot = Some(ls);
                /* **框内画面必须跟着滚**（owner 2026-12-02：「滚动一下就闪一下，
                   并且截图框内还保持不变，用户理解不了」）。
                   旧实现只把新行拼进 `long_shot` 缓冲，屏幕上的选区还停在
                   冻结帧 —— 用户看到的就是"闪了一下什么都没发生"。
                   现在把这一帧写回 `base` 的取样矩形：它有两个作用，
                   **两个都不能少** ——
                   ① 洞开着的时候屏幕上看到的是底下窗口的实时画面（见 `long_hole`），
                      这一帧写进 `base` 是"我们认定页面现在长这样"的记账，
                      `long_grab_changed` 下一滚就是拿它当基准比；
                   ② 一旦洞被 `long_hole_close()` 收掉（失败路径 / 结束），
                      `render()` 从 `base` 重画出来的就是**这一帧** ——
                      框里不会退回那张更旧的冻结图。 */
                self.long_write_base(frame, cur_w, fh);
                self.long_log_accept(fh, prev_h, same_base, same_tail, k, n_cands, "ok");
                /* **重绘限流**（只在手动滚动那一支）：洞里显示的是底下窗口的
                   实时画面，我们这边唯一要跟着变的只有提示条上那句「已拼 Npx」。
                   40ms 抓一帧、每帧都整屏重绘（8~10ms）会把 UI 线程占满，
                   抓帧被挤到 80ms 以上 —— **越拼越慢、越慢越漏**，正是这轮要修的病。
                   250ms 一次，肉眼看起来就是连续跳动的。失败分支本来就不重绘。 */
                let redraw = if quiet {
                    let now = std::time::Instant::now();
                    match self.long_render_at {
                        Some(t) if now.duration_since(t).as_millis() < 250 => false,
                        _ => {
                            self.long_render_at = Some(now);
                            true
                        }
                    }
                } else {
                    true
                };
                if redraw {
                    self.render();
                }
                true
            }
            Err(cur) => {
                /* 走到这里只有两种可能：没有新内容（`add <= 0`，到底了）
                   或撞到 `LONG_MAX_H`。两种都不拼，累计像素**原样放回**。 */
                /* `why` 只是**日志分类**，不影响下面的动作（三种结局都只放回 + 提示）：
                   `add <= 0` → `identical`（帧与长图尾部**逐行签名相同**，到底 / 纵向重复）；
                   `prev_h + add > LONG_MAX_H` → `maxh`；
                   其余（宽度 / 帧长度非法，真机上不该出现）→ `append`。
                   ⚠️ 这里的"相同"是**容差**口径（`ROW_SIG_TOL`），不是逐字节；
                   日志里的 `same_tail`（`long_tail_equal`）仍然是逐字节的，两者可以为
                   `identical` + `same_tail=0`。 */
                let add = fh - k;
                let why = if add <= 0 {
                    "identical"
                } else if prev_h + add > LONG_MAX_H {
                    "maxh"
                } else {
                    "append"
                };
                self.long_shot = Some(cur);
                self.long_log_accept(fh, prev_h, same_base, same_tail, k, n_cands, why);
                /* 中性文案：我们**分不清**"到底了"和"这块内容纵向重复"——
                   两种情况下帧与长图尾部都逐行相同。所以既不能只断言"内容重复"
                   （对一个正常滚到底的用户就是撒谎），也不能只写"到底"；
                   两种并列，并明说长截图对这种内容不适用。 */
                /* 撞上限和"到底"必须**分开说**：撞上限时画面明明在变，却告诉用户
                   "画面没有变化"就是撒谎，他会一直滚下去；而手动滚动这一支本来是
                   `quiet`（失败不弹）的，不单独提示的话，用户滚到 5000px 之后唯一的
                   感受就是"滚了不长"，完全不知道为什么。一场只提一次（40ms 一帧，
                   不节流会把提示条刷满）。 */
                if why == "maxh" {
                    if !self.long_maxh_told {
                        self.long_maxh_told = true;
                        self.long_capped = true;
                        /* 走 `long_log_pending` 而不是直接写盘：这里在 CTX 锁里，
                           项目纪律是**持锁不做 I/O**（WM_TIMER 分支出锁后统一落盘）。 */
                        self.long_log_pending
                            .push(format!("[long] maxh exit h={prev_h} cap={LONG_MAX_H}"));
                        /* ★ 到顶就**收工**（owner：「到最长高度了就会提示用户，并且停止滚动」）：
                           `exit_long` 撤钩子 / 撤穿透 / 填洞 / 还光标，**长图原样留着**，
                           用户接着保存 / 复制 / 贴图。提示必须放在它**之后** ——
                           `exit_long` 内部会 `show_notice("长截图结束…")`，顺序反了
                           用户就只看到那句泛泛的结束语，不知道是"到上限了"。 */
                        /* **收尾逐条做，不用 `exit_long`**：`exit_long` 内部也会
                           `show_notice` 一句"长截图结束"，紧接着我们再覆盖成这一句 ——
                           真机上第二次上屏**画了但看不见**（`draw_notice CAP` 有日志，
                           截图里却没有横幅）。这里改成只写一次提示、只画一帧，
                           没有"谁盖谁"的空间。收尾动作与 `exit_long` 逐条对齐。 */
                        self.long_on = false;
                        self.long_live_stop();
                        if self.long_hole.is_some() {
                            self.long_hole_close();
                        }
                        self.long_cursor_restore();
                        self.notice = Some((
                            format!("已到 {LONG_MAX_H}px 上限：长截图结束，可保存 / 复制 / 贴图"),
                            std::time::Instant::now(),
                        ));
                        self.notice_at = None;
                        self.notice_ttl = 6_000;
                        unsafe { SetTimer(self.hwnd, 1, 20, 0) };
                        self.render();
                    }
                } else if !quiet {
                    self.show_notice(
                        "画面没有变化：已经到底，或这块内容纵向重复（长截图对它不适用）".into(),
                    );
                }
                false
            }
        }
    }

    /// 选区要变了 → 拼好的长图作废，并**说一句**（不许静默丢）。
    ///
    /// 为什么必须作废而不是留着：长图是按 `long_rect` 这块取样矩形一帧一帧拼出来的，
    /// 框一改，画面上的框和交付的长图就不是同一块地方了 —— 用户点"复制"，粘出来
    /// 一条不属于框里的长图，比丢了他滚的 30 屏更难解释。
    fn drop_long(&mut self) {
        /* 手动滚动层先撤（幂等）：框变了就没有"这块要拼"了，抓帧定时器继续跑
           只会对着新矩形抓一堆无关的画面。 */
        self.long_live_stop();
        /* 新框 = 新的一场，"已到上限"那句提示不能跟着旧框留在屏幕上 */
        self.long_capped = false;
        /* 取样矩形要变了 → 先把洞收掉（0.6.15）：洞记的是**旧矩形**，
           框一改它就变成"屏幕上一块位置不对的透明窟窿"。 */
        if self.long_hole.is_some() {
            self.long_hole_close();
        }
        /* 步进也要清：换了取样矩形之后"上一滚走了多少"不再有参考意义
           （同一滚在不同高度/不同内容上可能落点不同，留着会把闸门带歪）。 */
        self.long_step = None;
        /* 光标也要还（和 `exit_long` 成对）：注入期间它被搬到过选区中心。
           若这一场还在跑（`long_on`），下一次注入会把它再搬回中心，`exit_long`
           时已无可还原 —— 光标停在最后一个落点。这是可接受的：用户改选区
           本来就等于放弃了这一场的位置记忆。 */
        self.long_cursor_restore();
        if self.long_shot.take().is_some() {
            self.show_notice("选区改了：长截图结果已丢弃（要重来请再点「长截图」）".into());
        }
    }

    /// 长截图结果 → PNG（交付时用）。没有结果时返回 None，调用方回退到原路径。
    fn long_png(&self) -> Option<Vec<u8>> {
        let ls = self.long_shot.as_ref()?;
        if ls.w <= 0 || ls.h <= 0 {
            return None;
        }
        screen::png_of_raw(&ls.px, ls.w as u32, ls.h as u32).ok()
    }

    /* ---------- 抓帧的四个动作：打洞 / 复原 / 滚+抓 / 稳定判定 ---------- */

    /// 把取样矩形在**合成结果**上打穿：这块像素的 **BGRA 四个字节全置 0**，然后立刻上屏。
    ///
    /// 为什么这是"去闪烁"的关键：覆盖层是 `UpdateLayeredWindow(ULW_ALPHA)` 上屏的，
    /// `bits` 的第 4 个字节就是**逐像素透明度**。把它压 0，选区在 DWM 合成里就变成
    /// 一个真正的透明洞 —— 底下那个窗口的实时画面直接透出来。
    /// 用户滚一下看到的是"页面真的滚了"；而老做法是
    /// `SW_HIDE` → 桌面裸露 → `SW_SHOW` 先贴出**旧的**冻结帧 → `render()` 再换成新帧，
    /// 一滚两三次跳变，就是 owner 说的"长截图还是有问题，它会闪烁"。
    ///
    /// 洞的范围**正好是取样矩形**，不多不少：
    /// - 洞比它小 → 抓帧会带进我们自己的选区框 / 四角把手，长图边缘出现蓝边；
    /// - 洞比它大 → 选区外面那块压暗冻结图也跟着透出来，像屏幕被捅了个窟窿。
    /// 代价：压在矩形里的那半圈蓝框和把手在洞开着的时候会隐形（成功路径一直开着，
    /// 直到下一滚失败 / 结束长截图才由 `long_hole_close` 填回来）。
    /// 这点"框线暂时消失"比整屏闪一次轻得多。
    ///
    /// ## ⚠️ 为什么必须连 RGB 一起清（0.6.14 真机修复，别改回只清 alpha）
    ///
    /// **这条链路是预乘 alpha 的**（`present()` 里 `AC_SRC_ALPHA` + `ULW_ALPHA`），
    /// DWM 的合成公式是 `dst = src + dst * (1 - a)`。
    /// 只把 alpha 写 0 时：`dst = src + dst` —— 也就是说 **RGB 被原样加到画面上去了**，
    /// 洞**从来没有真透明过**，它只是"把原来的颜色又叠了一遍"。
    /// 选区里多数是网页白底（`RGB = 255`），于是 owner 看到的是
    /// 「色板没问题，但长截图在滚动的时候会**变白**」。
    /// 更糟的是 `capture_virtual()` 抓到的也是这块白 —— 空白帧与长图尾部对不上
    /// → 重叠检测必然失败 → 走恢复路径 → 用户看到的是「还是没有滚动成功，
    /// 显示的还是截图的画面」。
    ///
    /// 预乘语义下"完全透明"只有一个写法：**RGBA 全零**（`a = 0` 时 `src` 必须是 0，
    /// 否则 `src` 会漏到合成结果里）。所以这里四个字节一起清。
    /// **抓帧前把覆盖层藏起来**（0.6.16 真机定论：这是唯一确定能滚的路径）。
    ///
    /// 为什么打洞不行：洞能让**命中测试**穿透（`WindowFromPoint` 实测返回浏览器
    /// 渲染子窗），但滚轮/键盘是**按焦点**投递的，而焦点在我们身上。
    /// Chromium 只在"窗口是激活前台"时处理滚轮：真机对照同一处
    /// 已激活 251659 像素差异 / 未激活 **0**。我们无论如何激活不了对方
    /// （`SetForegroundWindow` 被前台锁拒，`AttachThreadInput` 兜底也无效 ——
    /// 真机三次实测页面一格不动）。
    ///
    /// 藏起来之后系统**自动把前台交给底下那个窗口**，注入的滚轮就落在激活窗口上。
    /// 代价是这 400~900ms 里用户看不见覆盖层（一次跳变），但抓帧拿到的就是真页面，
    /// 拼完再把新画面画好、show 回来 —— 不会出现旧实现那种"桌面 → 旧画面 → 新画面"
    /// 的三跳（旧实现是 show 之后才 render）。
    ///
    /// `long_hole` 一并清掉：藏着的窗口不需要洞，留着会让 `render()` 去清一块
    /// 即将显示的画布。
    #[cfg(not(test))]
    fn long_hide_for_capture(&mut self) {
        self.long_hole = None;
        let cur = CUR.load(std::sync::atomic::Ordering::SeqCst);
        if cur != 0 {
            unsafe { ShowWindow(cur, SW_HIDE) };
        }
    }

    /// 抓帧结束：**先把新画面画好再显示**，然后收回前台。
    ///
    /// 顺序是这轮的重点：`render()` 必须在 `ShowWindow` 之前 —— 否则窗口一出现
    /// 贴的是上一次的 `bits`（旧帧），下一帧才被替换，用户就看到"闪两下"。
    /// 设前台是为了拿回 `Esc` / 工具栏（藏起来时系统把它给了底下窗口）。
    #[cfg(not(test))]
    fn long_show_after_capture(&mut self) {
        self.render();
        let cur = CUR.load(std::sync::atomic::Ordering::SeqCst);
        if cur != 0 {
            unsafe {
                ShowWindow(cur, SW_SHOW);
                SetForegroundWindow(cur);
            }
        }
    }

    #[cfg(test)]
    fn long_show_after_capture(&mut self) {}

    #[cfg(test)]
    fn long_hide_for_capture(&mut self) {}

    /// ⚠️ 0.6.16 起**生产路径不再调用它**：真机证明"洞能让命中测试穿透、但滚轮按焦点
    /// 投递"，所以改成了抓帧期间隐藏窗口（`long_hide_for_capture`）。这个函数保留是
    /// 因为它是"洞"这条路的唯一实现，`b4_long_*` 里还有几条用例在用它验证"打洞/补洞"
    /// 的像素语义；哪天恢复这条路（比如覆盖层改成不夺焦点）它就是现成的。
    #[allow(dead_code)]
    fn long_hole_open(&mut self) {
        let [x, y, w, h] = self.long_rect;
        if w <= 0 || h <= 0 {
            return;
        }
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.w), (y + h).min(self.h));
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        /* 记下**裁剪之后**的实际范围（不是 `long_rect` 的原始值）：
           `render()` 末尾补洞时用的是这个矩形，两者必须同一个口径 ——
           记原始值的话，选区贴出屏幕时补洞会去清一块画布外面的内存。 */
        let r = [x0, y0, x1 - x0, y1 - y0];
        self.punch_hole(r);
        /* ★ 洞进入"状态"：之后每一次 `render()` 都会把它重新打一遍（0.6.15 修 3） */
        self.long_hole = Some(r);
        /* ULW 提交的是整张位图：一次 `present()` 就把洞合成出去，不需要重画别的 */
        self.present();
    }

    /// 把矩形 `r`（**窗口内 0 基坐标**）里的像素**四字节（B/G/R/A）全清 0**。
    ///
    /// 这是"打洞"这个动作的**唯一**实现，两个调用点共用：
    /// · `long_hole_open` —— 开洞时清一次；
    /// · `render` 末尾 —— 每次重绘之后补回来（理由见 `long_hole` 字段的注释）。
    /// 绝不写第二份：两份的差距只会在"其中一份忘了连 RGB 一起清"或
    /// "裁剪口径不一致"上体现，而那两种错误在画面上都表现为"看起来正常、抓帧全错"。
    ///
    /// 越界部分自动裁进画布，所以调用方不需要自己 clamp。
    ///
    /// 实现是**逐行 memset**（不是逐像素写 4 个字节）：洞最大就是一块选区
    /// （真机常见 700×400 ≈ 28 万像素），而它现在挂在 **每一次 `render()`** 的末尾 ——
    /// 逐像素调 `write_bytes` 是每帧 28 万次调用，拖一笔就掉帧。逐行只需要 `h` 次。
    fn punch_hole(&mut self, r: [i32; 4]) {
        let (x0, y0) = (r[0].max(0), r[1].max(0));
        let (x1, y1) = ((r[0] + r[2]).min(self.w), (r[1] + r[3]).min(self.h));
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let row = self.w as usize * 4;
        let seg = (x1 - x0) as usize * 4;
        for yy in y0..y1 {
            let p = (yy as usize) * row + (x0 as usize) * 4;
            /* 这一行洞内的 `seg` 个字节全写 0 —— B/G/R/A 全 0 才是预乘意义下的
               "完全透明"（见 `long_hole_open` 的 ⚠️ 段） */
            unsafe { std::ptr::write_bytes(self.bits.add(p), 0, seg) };
        }
    }

    /// 把洞填回来。**唯一的收尾动作** —— 先摘掉"洞"这个状态（不摘的话下面这次
    /// `render()` 末尾会立刻把洞再打一遍，等于什么都没做），再 `render()`
    /// 从 `base` / `dim` 重算整块画布，像素与 alpha 一起重写
    /// （`base` / `dim` 的 alpha 恒为 255，见 `fill_base`），
    /// 所以"打洞之后必然 render"就是"画面不会停在透明洞上"的保证。
    ///
    /// 成功路径**不走这里**：`long_accept_frame` 里那一次 `render()` 只用来刷新
    /// 提示条/边框，洞继续留着 —— 屏幕上显示的是底下窗口的**实时画面**，
    /// 长图在背后增长（0.6.15 真机口径：用户要看到"页面真的在滚"）。
    fn long_hole_close(&mut self) {
        self.long_hole = None;
        self.render();
    }

    /// 打洞期间的一整套"滚 → 抓 → 判"：最多来 `LONG_ROLL_TRIES` 轮。
    ///
    /// **调用前必须已经 `long_hole_open()`**（否则抓到的是我们自己那张冻结帧）。
    /// 调用它之后，画面仍然是"洞"的状态 —— 收尾由调用方按 `LongGrab` 的结局决定。
    ///
    /// **每一轮里最多注入两次**（0.6.14 换的顺序，别改回去）：
    /// ① **主路径 —— 真实输入注入**（`long_scroll_target`）：搬光标 + `SendInput`
    ///    （**不挂**任何 EX 样式：洞已经把命中测试让给底下窗口了，再挂穿透会让
    ///    注入的那一记落空 —— 真机对照见那里的 ⚠️ 段）。Chromium / Electron /
    ///    VS Code 这一族容器收到 `WM_MOUSEWHEEL` 会**忽略 lParam 坐标**，
    ///    改调 `GetCursorPos()`；只有真注入能把"滚哪里"这件事定死。
    /// ② **兜底 —— PostMessage**：主路径之后画面**一个像素都没变**（到底了？
    ///    还是目标窗口压根没收到？）时，再往 `RealChildWindowFromPoint` 解析出的
    ///    **最深子窗口**投一记。为什么要有这条：某些 WebView / 列表控件的内容区
    ///    是嵌在子窗口里的，投给顶层窗没有任何反应。
    ///    0.6.15 起这条兜底才真有机会被走到：放大镜不再进帧（见 `loupe_rect`），
    ///    `changed` 判定从"永远为真"变回"页面真的动了才为真"。
    /// 两记都试完还是没变，就交给 `LONG_ROLL_TRIES` 那层循环再来一轮
    /// （换成别的窗口时，第一记常常只用来抢焦点）。
    fn long_roll_and_grab(&mut self) -> LongGrab {
        /* 本轮**到底见没见过帧**：全试完都抓不到帧 → `Failed`（抓屏坏了）；
           抓到了但一个像素都没变 → `NoScroll`（到底了 / 焦点不对）。
           两种给用户的话完全不同，所以必须分开记 —— 只看最后那一次抓帧的话，
           兜底那一记刚好赶上抓屏抖动就会被误报成"抓帧失败"。 */
        let mut saw_frame = false;
        for _ in 0..LONG_ROLL_TRIES {
            /* 落点 = 取样矩形中心（用户框的就是"这块要滚"，光标可能停在工具栏上） */
            let sx = self.ox + self.long_rect[0] + self.long_rect[2] / 2;
            let sy = self.oy + self.long_rect[1] + self.long_rect[3] / 2;
            /* ① 主路径：真注入。闩在**注入前后**成对置位/清除 ——
               注入进来的滚轮若因为我们自己的 bug 又落回本窗，`wnd_proc` 会看到这个闩
               并直接吃掉，不会拿着 `CTX` 锁再进 `long_scroll`（那是自死锁）。 */
            self.long_injecting = true;
            let inj = unsafe { long_scroll_target(sx, sy) };
            /* 闩要在**抓帧之前**放开：抓帧要等 80ms + 最多 8×45ms，
               一直闩着会把用户在这期间真的滚的那一下也一起吃掉。
               而 `SendInput` 返回时事件已经进了系统队列，注入本身早已完成。 */
            self.long_injecting = false;
            let mut grab = self.long_grab_stable();
            if matches!(&grab, LongGrab::Frame(..)) {
                saw_frame = true;
            }
            let mut changed = self.long_grab_changed(&grab);
            /* ② 兜底：只有"抓到帧但一个像素都没变"才补一记。
               `Unsettled` / `Failed` 不补 —— 前者还在滚（再补只会更乱），
               后者是抓屏本身失败（补滚轮不解决问题）。 */
            if !changed && matches!(&grab, LongGrab::Frame(..)) {
                unsafe { long_post_scroll(sx, sy) };
                grab = self.long_grab_stable();
                if matches!(&grab, LongGrab::Frame(..)) {
                    saw_frame = true;
                }
                changed = self.long_grab_changed(&grab);
            }
            /* ③ 纯色帧守卫：只在"这一帧本来会被当成新内容"的时候才判 ——
               若它连 `base` 都一样，那属于"没滚动"，`NoScroll` 那条路更准确
               （否则真有页面在滚动途中命中纯色带时会被误报成"读不到"）。
               **尺寸也必须对得上**：宽/高被夹过 = 选区贴到屏幕边，那种情况的
               正确提示是"贴到屏幕边了"（由 `long_scroll` 判）。这里不拦的话，
               "贴边 + 恰好纯色"会被抢答成"读不到这块内容"，把真凶藏起来。 */
            if changed {
                let uniform = match &grab {
                    LongGrab::Frame(frame, fw, fh) => {
                        *fw == self.long_rect[2]
                            && *fh == self.long_rect[3]
                            && frame_is_uniform(frame, *fw, *fh)
                    }
                    _ => false,
                };
                if uniform {
                    grab = LongGrab::Blank;
                }
            }
            /* 埋点：每次滚 + 抓一行，字段固定（见 `long_log_roll`） */
            self.long_log_roll(sx, sy, inj, changed, &grab);
            match grab {
                /* 真的变了才收：逐字节相同 = 这一滚没生效，别把旧内容再拼一遍
                   （交给下一轮再试，`LONG_ROLL_TRIES` 允许再来一次）。 */
                LongGrab::Frame(frame, fw, fh) if changed => {
                    return LongGrab::Frame(frame, fw, fh);
                }
                LongGrab::Frame(..) => {}
                /* 抓不到帧也再来一轮：真机上 `capture_virtual` 会偶发失败
                   （全屏独占程序刚切走的那一瞬），补一记常常就好了。
                   `saw_frame` 只决定**最后报哪一种结局**（见过帧 → "没滚动"，
                   全程没见过 → "抓帧失败"），不决定要不要重试 —— QA 复判指出
                   原来写 `Failed if saw_frame` 时，首轮就失败其实立刻返回、
                   和注释承诺的"允许再来一轮"不符。 */
                LongGrab::Failed => {}
                other => return other,
            }
        }
        if saw_frame {
            LongGrab::NoScroll
        } else {
            LongGrab::Failed
        }
    }

    /// `grab` 里那一帧算不算**新内容**（只有 `Frame` 才可能算数）。
    ///
    /// 抽成方法是为了让"主路径之后判一次、兜底之后再判一次"用的是**同一把尺子** ——
    /// 两处各写一遍判据，迟早会有一处漏改（例如只比了 R 通道）。
    ///
    /// 判据是"与 `base` 里同一块**不完全相同**"（`long_frame_same_as_base`）。
    /// 洞里露的是界面实时画面：它连一个像素都没变，就是页面根本没动
    /// （到底了 / 焦点不在可滚动的地方 / 目标窗口把第一记滚轮当"抢焦点"吃掉了）。
    fn long_grab_changed(&self, grab: &LongGrab) -> bool {
        match grab {
            LongGrab::Frame(frame, fw, fh) => !self.long_frame_same_as_base(frame, *fw, *fh),
            _ => false,
        }
    }

    /// 每次"滚 + 抓"留一行日志（字段固定，方便 owner 直接贴回来）。
    ///
    /// `inj` = `SendInput` 的返回值：`1` = 这一记真的进了系统输入队列；
    /// `0` = 被 UIPI / 会话隔离 / 输入桌面挡掉了（此时只剩 PostMessage 兜底，
    /// 而它正是 Chromium 不认的那条路 → 一定滚不动，看日志就能一眼定性）。
    /// `changed` = 这一帧相对 `base` 有没有变；`blank` = 是不是被纯色守卫生拦下。
    /// `echo` = **本场累计**被当成"注入回声"吃掉的滚轮条数（见 `long_echo_n`）：
    /// 一直是 `0` 说明注入的那些滚轮都落到点上了；`持续变大` 说明这台机器上有
    /// 驱动 / 远程桌面把滚轮同步回投给我们（那时只能靠 `dwExtraInfo` 兜住，不至于自滚）。
    ///
    /// **只入队、不落盘**：调用点（`long_roll_and_grab`）在 `CTX` 锁内，
    /// 而 `log_runtime` 是 create_dir_all + append + writeln —— 持锁做磁盘 I/O
    /// 会把每滚两次的文件操作按在 UI 线程的锁里。真正写盘在 `wnd_proc` 出锁之后，
    /// 见 `long_log_pending` 的注释。
    fn long_log_roll(&mut self, sx: i32, sy: i32, inj: u32, changed: bool, grab: &LongGrab) {
        let [x, y, w, h] = self.long_rect;
        let inj_s = if inj > 0 { "ok" } else { "0" };
        self.long_log_pending.push(format!(
            "[long] rect=({x},{y},{w},{h}) pt=({sx},{sy}) inj={inj_s} changed={} blank={} echo={}",
            if changed { 1 } else { 0 },
            if matches!(grab, LongGrab::Blank) { 1 } else { 0 },
            self.long_echo_n,
        ));
    }

    /// 每次**接帧**留一行诊断日志（`long_accept_frame` 的收口，字段固定）。
    ///
    /// 为什么要它：真机上出现过一对自相矛盾的观测 ——
    /// `[long] ... inj=ok changed=1 blank=0`（`long_frame_same_as_base` 说帧与
    /// `base` 的取样矩形**不同**），紧接着 `long_accept_frame` 走 `Err` 分支、
    /// 报「画面没有变化」（`stack_overlap_ex` 返回 `Some((fh, 0))`，即帧与**长图尾部**
    /// 逐行相同）。这两个判据在代码上必然是同真同假的（`long_shot` 就是从 `base`
    /// 裁的、成功拼接时又把帧写回 `base`），所以必须把两条判据的**原始结论**
    /// 并排打出来，再看 `k` / `cands` / `why` 定案。
    ///
    /// ⚠️ **两条尺子的口径现在不一样**（0.6.16 起）：`same_base` / `same_tail` 都是
    /// **逐字节**的比较，而 `stack_overlap_ex` 的"整帧没动"守卫是**容差签名**
    /// （`ROW_SIG_TOL`）。所以"`same_tail=0` + `why=identical`"不再矛盾 ——
    /// 那是"重渲染过、逐字节不同、但每行签名都在容差内"（浏览器滚动后很常见）。
    /// 反过来 `same_tail=1` 仍然必然推出 `why=identical`。看日志时别按老口径读。
    ///
    /// `why` 是固定词表（方便 grep）：
    /// - `identical` —— `add == 0`：帧与长图尾部逐行签名相同（到底 / 纵向重复）；
    /// - `nooverlap` —— `stack_overlap_ex` 返回 `None`（挑不到可信重叠）；
    /// - `step` —— 位移 90% 校验拒绝（挑中了一个极小的对齐点）；
    /// - `maxh` —— 撞 `LONG_MAX_H`（5000 行）；
    /// - `append` —— `long_append` 的**其余** `Err`（宽度 / 帧长度非法，真机不该出现）；
    /// - `ok` —— 真接上了。
    ///
    /// 和 `long_log_roll` 一样**只入队、不落盘**：本函数在 `CTX` 锁内被调到
    /// （`long_scroll` ← `wnd_proc`），持锁做文件 I/O 是本文件自己立的规矩不许。
    /// 收口在 `wnd_proc` 出锁之后的 `std::mem::take`，见 `long_log_pending` 的注释。
    fn long_log_accept(
        &mut self,
        fh: i32,
        prev_h: i32,
        same_base: bool,
        same_tail: bool,
        k: i32,
        cands: usize,
        why: &str,
    ) {
        self.long_log_pending.push(format!(
            "[long] accept fh={fh} prev_h={prev_h} same_base={} same_tail={} k={k} cands={cands} why={why}",
            if same_base { 1 } else { 0 },
            if same_tail { 1 } else { 0 },
        ));
    }

    /// 这一帧和 `base` 里取样矩形那块**一样吗**（frame 是 RGBA，base 是 BGRA）。
    ///
    /// 只比 RGB，不比 alpha：`frame` 的 alpha 恒为 255（`crop_rgba` 填的），
    /// 而 `base` 的 alpha 从不参与比较（打洞打在 `bits` 上、四字节全 0，
    /// `base` 一直是原样那帧）—— 比 alpha 只会让"一模一样"这个判据永远为假。
    fn long_frame_same_as_base(&self, frame: &[u8], fw: i32, fh: i32) -> bool {
        let rows = fh.min(self.long_rect[3]);
        let cols = fw.min(self.long_rect[2]);
        if rows <= 0 || cols <= 0 {
            return false;
        }
        let stride = self.w as usize * 4;
        for yy in 0..rows {
            let drow = (self.long_rect[1] + yy) as usize * stride;
            let srow = (yy as usize) * (fw as usize) * 4;
            for xx in 0..cols as usize {
                let di = drow + (self.long_rect[0] as usize + xx) * 4;
                let si = srow + xx * 4;
                if di + 3 >= self.base.len() || si + 3 >= frame.len() {
                    return false;
                }
                if self.base[di] != frame[si + 2]
                    || self.base[di + 1] != frame[si + 1]
                    || self.base[di + 2] != frame[si]
                {
                    return false;
                }
            }
        }
        true
    }

    /// 把一帧（RGBA）写回 `base` 的取样矩形（`base` 是 BGRA，所以逐像素换序）。
    ///
    /// 这是"我们认定页面现在长这样"的**唯一记账动作**，两个调用点共用：
    /// · `long_accept_frame_ex` 拼接成功后 —— 下一次「有没有变」拿它当基准；
    /// · `long_live_rebase` 手动滚动第一拍 —— 把基准拉到"现在屏幕上的样子"。
    /// 绝不写第二份：漏换序 / 漏 alpha 的那一份只会表现为"洞一收掉就退回旧画面"，
    /// 而那在真机上看起来像"长截图自己乱跳"。
    fn long_write_base(&mut self, frame: &[u8], fw: i32, fh: i32) {
        let (rx, ry) = (self.long_rect[0], self.long_rect[1]);
        let rows = fh.min(self.long_rect[3]);
        let cols = fw.min(self.long_rect[2]);
        if rows <= 0 || cols <= 0 {
            return;
        }
        let stride = self.w as usize * 4;
        for yy in 0..rows {
            let drow = (ry + yy) as usize * stride;
            let srow = (yy as usize) * (fw as usize) * 4;
            for xx in 0..cols as usize {
                let di = drow + (rx as usize + xx) * 4;
                let si = srow + xx * 4;
                if di + 3 < self.base.len() && si + 3 < frame.len() {
                    self.base[di] = frame[si + 2];
                    self.base[di + 1] = frame[si + 1];
                    self.base[di + 2] = frame[si];
                    self.base[di + 3] = 255;
                }
            }
        }
    }

    ///
    /// 按**定死的取样矩形**从整屏抓帧里裁一帧（虚拟桌面坐标 → 抓帧缓冲坐标）。
    ///
    /// `+ self.ox - shot.x` 这两项在真机上恒等于 0（`ox` 就是建 `Ctx` 时那个
    /// `shot.x`），写全是为了让"两套坐标"这件事在代码里看得见 ——
    /// 只写 `long_rect[0] - shot.x` 会被下一个读代码的人当成笔误。
    #[allow(dead_code)] // 只有注入那条兜底（`long_grab_stable`）还在用它
    fn long_crop_shot(&self, shot: &screen::Shot) -> Option<(Vec<u8>, i32, i32)> {
        let r = [
            self.long_rect[0] + self.ox - shot.x,
            self.long_rect[1] + self.oy - shot.y,
            self.long_rect[2],
            self.long_rect[3],
        ];
        crop_rgba(&shot.rgba, shot.w as i32, shot.h as i32, r)
    }

    /// 整屏抓一次，再按取样矩形裁一帧。
    ///
    /// 抓的是 `GetDC(0)` 上那份**合成后**的桌面：洞里是底下窗口的实时像素。
    /// 单测里没有这一支（见下面 `cfg(test)` 那份说明）。
    #[cfg(not(test))]
    fn long_capture_frame(&self) -> Option<(Vec<u8>, i32, i32)> {
        let shot = screen::capture_virtual().ok()?;
        self.long_crop_shot(&shot)
    }

    /// **只抓取样矩形那一块**（手动滚动专用，0.6.17）。
    ///
    /// 与 `long_capture_frame`（整屏 16MB 再裁）的区别只有一个：便宜一个数量级。
    /// 这不是优化洁癖 —— 抓帧周期就是拼图的最小时间步长（见 `LONG_LIVE_MS`），
    /// 整屏 `BitBlt` 的十几毫秒直接把周期顶到 100ms 以上，手一快就跨过一屏、
    /// 重叠断掉、丢内容（owner：「有些明明滚到了但是没有在长截图里面」）。
    ///
    /// 抓的就是取样矩形本身，所以**没有裁剪偏移**：返回的帧宽高必须与
    /// `long_rect` 完全相等，差一行就整段错位（调用方拿 `fw != want_w` 兜住）。
    #[cfg(not(test))]
    fn long_capture_rect_frame(&self) -> Option<(Vec<u8>, i32, i32)> {
        let (x, y) = (
            self.ox + self.long_rect[0],
            self.oy + self.long_rect[1],
        );
        let (w, h) = (self.long_rect[2], self.long_rect[3]);
        if w <= 0 || h <= 0 {
            return None;
        }
        let shot = screen::capture_rect(x, y, w, h).ok()?;
        if shot.w as i32 != w || shot.h as i32 != h {
            return None;
        }
        Some((shot.rgba, w, h))
    }

    /// 抓一帧**停稳了**的画面：连续两张一样才算数，最多抓 `LONG_POLL_TRIES` 张。
    ///
    /// 为什么要"抓两次"：一格滚轮投下去之后，浏览器/Electron 会跑 200~350ms 的
    /// 平滑滚动动画。老实现固定 `Sleep(80)` 就抓，抓到的常常是动画中间态 ——
    /// 行内容是半滚动 / 重采样过的，重叠检测必然对不准，叠出来中间就会重复一段
    /// 或吃掉一段（owner：「中间显示有时候会显示不正确」）。
    ///
    /// 判"停稳"用**采样行**（`long_row_diffs`）而不是整帧：一帧 2560×1600×4 ≈ 16MB，
    /// 每 45ms 比一次整帧就是纯浪费。
    #[cfg(not(test))]
    fn long_grab_stable(&self) -> LongGrab {
        /* 第一拍先等一记：滚轮消息投给目标窗口之后，它要收下、重排，才开始重绘。
           等不够的症状是抓到"滚动前"那张（等于这一滚白滚）。 */
        unsafe { Sleep(LONG_SETTLE_MS) };
        /* `prev` 只用来跟这一张比，比完就被这一张顶掉（移动，不复制 ——
           每轮 clone 一次 16MB 的整屏帧，八轮就是上百兆白拷）。 */
        let mut prev: Option<Vec<u8>> = None;
        for i in 0..LONG_POLL_TRIES {
            let Some((frame, fw, fh)) = self.long_capture_frame() else {
                return LongGrab::Failed;
            };
            if let Some(p) = prev.as_ref() {
                /* **严格 0**：一条采样行都不能真变。
                   插入符 / 噪点已被 `long_row_diffs` 的像素数阈值挡在外面，
                   所以这里不再需要"<= 1 条"那种放宽（放宽会把内部面板滚动的
                   半滚动帧当停稳收下 —— QA 的 H5 探针）。 */
                if long_row_diffs(p, &frame, fw, fh) == 0 {
                    return LongGrab::Frame(frame, fw, fh);
                }
            }
            prev = Some(frame);
            if i + 1 < LONG_POLL_TRIES {
                unsafe { Sleep(LONG_POLL_MS) };
            }
        }
        /* 抓满还在变：**不用**这一帧。拼进半滚动的中间态，错的内容会留在成品里
           且不可恢复；少拼一屏用户再滚一下就好。 */
        LongGrab::Unsettled
    }

    /// 单测版：绝不真抓屏（会把跑测试那台桌面的画面截进来），
    /// 也不真滚别人的窗口（会把用户正在看的页面滚走）。
    /// 假帧由 `LONG_TEST_SHOT` 队列注入，取一张少一张 —— 一轮"滚+抓"
    /// 可能连抓两张，所以注入点必须是队列不能是单槽，否则"两次一样 = 没滚动"
    /// 这条路径根本喂不出来。
    #[cfg(test)]
    fn long_grab_stable(&self) -> LongGrab {
        /* 顺手"读"一下这几个时序常量：真抓帧那一支在 test 构建里被编掉，
           不读它们就会变成"死常量"并冒一堆 dead_code 警告。 */
        let _ = (
            LONG_SETTLE_MS,
            LONG_POLL_MS,
            LONG_POLL_TRIES,
            LONG_ROLL_TRIES,
            LONG_LIVE_MS,
            LONG_TIMER,
        );
        let Some(shot) = LONG_TEST_SHOT.with(|s| {
            let mut q = s.borrow_mut();
            if q.is_empty() {
                None
            } else {
                Some(q.remove(0))
            }
        }) else {
            return LongGrab::Failed;
        };
        match self.long_crop_shot(&shot) {
            Some((f, w, h)) => LongGrab::Frame(f, w, h),
            None => LongGrab::Failed,
        }
    }
}

/// 两张**同尺寸**的帧有几个**采样行真的变了**（0 = 看起来一样）。
///
/// 采样 **9 条**（0, 1/8, 1/4, …, 7/8, 末行）：滚动是整幅平移，抽中的行只要有内容
/// 就一定跟着动；9 条还能兜住"采样行正好落在留白带里"（留白行永远差不动，
/// 采样点密一倍，被留白吞掉全部采样点的概率就低一个量级）。
/// 每条 2560×4 = 10KB，一次判断 ~92KB —— 与整帧 16MB 相比可以忽略，
/// 而这件事每 45ms 要做一次。
///
/// **"变"的判据不是"逐字节不等"，而是"差得够多"**（QA 的 H5 探针）：只看"有没有
/// 差别"的话，闪烁插入符 / 单像素噪点也会被当成"画面还在动"，于是这类页面永远
/// 等不到停稳（长截图直接不可用）。改成数**差异像素个数**：
/// - 闪烁插入符 2~3 px、抗锯齿噪点几个 px → **不算变**（正是老代码 `<= 1` 那条
///   豁免想解决的事，用更准的判据一次解决，不必再放宽"几条采样行"）；
/// - 内部滚动面板 / 整幅平移 → 整行上千 px → **算变**（QA 那条实测路径被堵住）。
///
/// 阈值 `thr = (w/64).max(8)`：2560 宽的行 → 40px；很窄的选区（W=6）→ 8px 兜底，
/// 否则"整行变才 6px"永远低于阈值 → 提前误判成停稳。
///
/// ⚠️ 残留退化（写在这里免得以后有人当 bug 报）：选区里有一块 **~200px 宽的视频 /
/// GIF** 时，每拍差异远超阈值 → 永远收不住 → 每滚一次白烧 8 拍然后报"页面还在滚动"。
/// 安全（不会拼错），但那一块内容在长截图里就做不了。
fn long_row_diffs(a: &[u8], b: &[u8], w: i32, h: i32) -> i32 {
    if w <= 0 || h <= 0 {
        return i32::MAX;
    }
    let stride = (w as usize) * 4;
    if a.len() < (h as usize) * stride || b.len() < (h as usize) * stride {
        return i32::MAX;
    }
    let thr = (w / 64).max(8);
    let px = w as usize;
    let mut changed = 0;
    /* 9 个等分采样点，去重（短帧上 i*(h-1)/8 可能撞在一起） */
    let mut ys = [0i32; 9];
    let mut n = 0;
    for i in 0..9i32 {
        let y = (i * (h - 1)) / 8;
        if y >= 0 && y < h && !ys[..n].contains(&y) {
            ys[n] = y;
            n += 1;
        }
    }
    for &y in &ys[..n] {
        let o = (y as usize) * stride;
        let (ra, rb) = (&a[o..o + stride], &b[o..o + stride]);
        if ra == rb {
            continue;
        }
        let mut diff = 0;
        for i in 0..px {
            let q = i * 4;
            if ra[q..q + 3] != rb[q..q + 3] {
                diff += 1;
                if diff >= thr {
                    break;
                }
            }
        }
        if diff >= thr {
            changed += 1;
        }
    }
    changed
}

/// 这一帧是不是**一整片纯色**（所有像素的 RGB 完全相同）。
///
/// **为什么必须有这道守卫**（owner 0.6.14 真机两条现象的共同收口）：
/// · 被 DWM 保护、不许截屏的窗口（DRM 视频 / 部分 UWP / 带
///   `WDA_EXCLUDEFROMCAPTURE` 的窗口）在 `capture_virtual()` 里是一块**纯黑**；
/// · 洞没真打穿时（alpha 归 0 而 RGB 还在，见 `long_hole_open` 的 ⚠ 段）是一块**纯白**；
/// · 用户刚好框到一块桌面背景 / 空白页，本来就纯色。
///
/// 这类帧**绝不能进拼接**：纯色帧与长图尾部"任何位置都对得上"，
/// `stack_overlap` 会挑出一个完全自负的极小重叠解 —— 成品看起来"拼上了"，
/// 内容全是错的、且不可恢复。宁可明确报"读不到这块"，让用户换内容再试。
///
/// 只比 RGB 不比 alpha：`crop_rgba` 填的 alpha 恒为 255，比它没有信息量。
///
/// 尺寸非法或**长度不够**返回 `false` —— 那不属于"纯色"，是"这帧坏了"，
/// 由调用方的 `LongGrab::Failed` 那条路负责（别让两种病共用一句话）。
fn frame_is_uniform(px: &[u8], w: i32, h: i32) -> bool {
    if w <= 0 || h <= 0 {
        return false;
    }
    let need = (w as usize) * (h as usize) * 4;
    if px.len() < need {
        return false;
    }
    let (r0, g0, b0) = (px[0], px[1], px[2]);
    for p in px[..need].chunks_exact(4) {
        if p[0] != r0 || p[1] != g0 || p[2] != b0 {
            return false;
        }
    }
    true
}

/// 从 `top` 出发，按 `(sx, sy)` 一路往下找**最深的那层子窗口**。
///
/// 为什么不能只投顶层窗：Chromium / VS Code / 多数 WebView 的**内容区是嵌在子窗口
/// 里的**，顶层窗收到 `WM_MOUSEWHEEL` 往往只把它转给焦点控件 —— 而焦点可能根本
/// 不在滚动区（用户刚点过工具栏）。一路走到底，投给真正"装内容"的那一层，命中率高得多。
///
/// 用 `RealChildWindowFromPoint` 而不是 `ChildWindowFromPoint`：前者会**跳过
/// `WS_EX_TRANSPARENT` 的子窗口**（我们自己的浮层就是这种），正是我们要的语义。
///
/// ⚠️ 它要的是**父窗客户区坐标**，不是屏幕坐标 —— 所以每一层都得重新
/// `ScreenToClient`（`(sx, sy)` 始终是屏幕坐标，跨层不变，别自作聪明去减偏移）。
///
/// 循环上限 8 层：`RealChildWindowFromPoint` 找不到更深的孩子时会**原地返回父窗**，
/// 正常两三层就到底；封顶纯粹是防御（万一某台机器上它返回了别的句柄，
/// 也不能让 UI 线程在这里转圈 —— 调用点可是握着 `CTX` 锁的）。
#[cfg(not(test))]
unsafe fn long_deepest_child(top: Hwnd, sx: i32, sy: i32) -> Hwnd {
    let mut h = top;
    for _ in 0..8 {
        let mut p = PointI { x: sx, y: sy };
        if ScreenToClient(h, &mut p) == 0 {
            break;
        }
        let c = RealChildWindowFromPoint(h, p);
        /* 0 = 这个点上没有子窗；c == h = 已经到底了（`RealChildWindowFromPoint`
           在"点落在父窗自己的非子窗区域"时就是这个返回）。两种都收手。 */
        if c == 0 || c == h {
            break;
        }
        h = c;
    }
    h
}

/// **兜底路径**：把"这一滚"用 `PostMessageW` 投给底下那个窗口。
///
/// 0.6.14 起它从"主路径"降级成**兜底**（主路径是 `long_scroll_target` 的真注入）。
/// 保留它的理由：注入被 UIPI 挡掉（`SendInput` 返回 0）、或目标窗口只吃消息不吃
/// 真实输入时，它还有一线机会；而且它对**同进程 / 老式 win32 控件**其实是有效的。
///
/// 目标窗口用 `pick_window_hwnd` 找 —— 它已经解决了"覆盖层整屏 topmost，
/// `WindowFromPoint` 只会命中自己"这个坑（沿 z 序往下找第一个"别人的、可见的、
/// 含这个点的"顶层窗）。**不能再走"先 SW_HIDE 再 WindowFromPoint"**：
/// 那正是闪烁的来源，何况现在已经不藏窗口了，那个顺序根本拿不到目标。
/// 拿到顶层窗之后再 `long_deepest_child` 往内容层里钻。
#[cfg(not(test))]
unsafe fn long_post_scroll(sx: i32, sy: i32) {
    let target = pick_window_hwnd(sx, sy);
    if target == 0 {
        return;
    }
    let hwnd = long_deepest_child(target, sx, sy);
    /* delta = -120（向下一格）放在 wParam 高字；屏幕坐标放在 lParam。
       **Post 不 Send**：见 extern 块里的注释（Send 会跨进程同步等，
       对方卡住就等于我们这条握着 CTX 锁的 UI 线程卡住）。 */
    let wp = ((((-120i32) as u32) & 0xFFFF) << 16) as usize;
    let lp = ((((sy as u32) & 0xFFFF) << 16) | ((sx as u32) & 0xFFFF)) as isize;
    PostMessageW(hwnd, WM_MOUSEWHEEL, wp, lp);
}

/// **主路径**：把"这一滚"当作**真实输入**注入系统（`(sx, sy)` = 落点的屏幕坐标）。
///
/// ## 为什么不能再靠 `PostMessageW(WM_MOUSEWHEEL)`
///
/// Chromium / Electron / VS Code 这一族容器收到 `WM_MOUSEWHEEL` 时会
/// **忽略 lParam 里的坐标**，改调 `GetCursorPos()` 去问"现在光标在哪、该滚哪个
/// 子控件"（社区已验证的结论）。而此刻真实光标可能停在我们的工具栏上、甚至选区外
/// —— 于是它滚的不是选区里的内容。用户的体感就是
/// 「长截图在滚动的时候还是**没有滚动成功**」。
/// 真注入没有这个自由度：我们把光标**搬到**选区中心，系统问出来的答案就是那个点。
///
/// ## ⚠️ 前提：注入前**必须先把目标窗口激活**（0.6.16 真机根因）
///
/// 这是 0.6.15 之后仍然"滚不动"的**真正原因**，比下面那段样式问题更根本。
///
/// 长截图全程焦点都在我们自己的覆盖层（`AMSnipNative`）上。而 Chromium 系
/// （Chrome / Electron / VS Code / WorkBuddy）**在窗口未激活时根本不处理
/// `WM_MOUSEWHEEL`** —— 消息收到了、直接丢。于是 `SendInput` 返回 1
/// （`inj=ok` 照样打进日志，因为"事件入队成功"是真的），页面却一格没动，
/// 最终长图高度恒等于选区高度。
///
/// 同一台机器、同一段聊天、同一个光标位置做过对照实验：
/// · 目标窗口**已激活** + `mouse_event(MOUSEEVENTF_WHEEL)` → 聊天真的滚了
///   （滚前/滚后同一块选区差 **251659** 个像素）；
/// · 目标窗口**未激活**（让记事本抢走焦点）→ 页面**一个像素都没动**（差 **0**）。
/// 两次 `inj=` 都是 ok，所以这条日志**不能**用来判断"页面滚了没有"。
///
/// 结论：`SetForegroundWindow(target)` 是这一滚的**前置条件**，不是礼貌动作。
/// 而且注入完**必须把前台还给覆盖层**，否则长截图退不出去（见 ⑤）。
///
/// ## ⚠️ 这里**绝不能**挂 `WS_EX_TRANSPARENT`（别加回来）
///
/// 0.6.14 的实现里，注入前后会给自己 `| WS_EX_TRANSPARENT`、`Sleep(15)`、再还原
/// 原值，理由是"别让这一记砸到自己头上"。**这个理由是错的**：
/// 洞（`long_hole_open` 把选区像素 BGRA 全清零）在**这一刻已经**把命中测试穿透给
/// 底下的窗口了 —— `WindowFromPoint(选区中心)` 实测返回的就是
/// `Chrome_RenderWidgetHostHWND`（WorkBuddy 的渲染子窗）。
/// 再挂一层 `WS_EX_TRANSPARENT` 是**多余**，而且**有害**：它让系统的输入路由在
/// 派发鼠标消息时也跳过本窗，注入的滚轮于是谁都没收到。
///
/// ⚠️ **但别把"删掉它就修好了"当成结论**（0.6.15 的误判）：真机复测证明
/// 删掉之后仍然滚不动，因为还有上面那条"未激活"在拦。样式这一步仍然必须保持
/// "不挂"，只是它**不是唯一原因**，也不足以单独修好。
///
/// 顺带省下来的：不碰任何窗口样式，就不需要"读原值 / 判空 / 成对还原"那一整套，
/// 少一类"漏还原 = 界面永久点不动"的事故面。
///
/// ## 五步，**顺序不能换**
/// ① `GetForegroundWindow()` 记下现在的前台（正常就是我们的覆盖层）；
/// ② `pick_window_hwnd(sx, sy)` 找出这一滚该落到谁头上（和兜底路径
///    `long_post_scroll` 复用同一个挑选逻辑，**不要**另写一套）；
/// ③ 若目标不是当前前台 → `SetForegroundWindow(target)` + `Sleep(30)`：
///    等激活**真正生效**再注入（未激活的 Chromium 直接丢滚轮，见上）；
/// ④ `SetCursorPos(sx, sy)` + `SendInput` 一记 `MOUSEEVENTF_WHEEL`
///    （`mouseData = -120` = 向下一格）+ `Sleep(20)`：等事件进队并被消化；
/// ⑤ 把前台还给 ① 记下的那个窗口（必要时用 `AttachThreadInput` 破前台锁）。
///
/// 光标位置**不在这里还原**（见 `Ctx::long_cursor_prev`）：Chromium 每一滚都要
/// 现读一次光标，来回跳会让它滚错对象。整场结束由 `long_cursor_restore` 还一次。
///
/// 返回 `SendInput` 的返回值 = **成功注入的事件条数**（0 = 一条都没进去，
/// 通常是 UIPI / 会话隔离挡的；此时只剩 PostMessage 兜底）。调用方把它写进
/// `[long] inj=` 埋点，owner 一条日志就能定性。**注意 1 只代表"进队了"，
/// 不代表"页面滚了"** —— 那还取决于 ③ 的激活有没有成功。
#[cfg(not(test))]
unsafe fn long_scroll_target(sx: i32, sy: i32) -> u32 {
    let cur = CUR.load(std::sync::atomic::Ordering::SeqCst);
    if cur == 0 {
        return 0;
    }
    /* ① 先记下"现在的前台是谁"。长截图全程它都是我们的覆盖层（`AMSnipNative`），
       但要现读而不是写死 `cur`：真机上别的程序可能在这一滚的间隙抢走前台。 */
    let prev = GetForegroundWindow();
    /* ② 找出这一滚该交给谁。`pick_window_hwnd` 已经解决了"覆盖层整屏 topmost，
       `WindowFromPoint` 只会命中自己"这个坑（沿 z 序往下找第一个"别人的、可见的、
       含这个点的"顶层窗），兜底路径 `long_post_scroll` 用的也是它。 */
    let target = pick_window_hwnd(sx, sy);
    /* ③ **先激活，再注入**。顺序颠倒（先注入后激活）等于白滚：未激活的
       Chromium 收到滚轮当场丢掉，不会"等激活了再补处理"。
       `target == 0`（认不出底下是谁）时不激活、照旧往下注入 ——
       赌一把总比因为认不出窗口就把这一滚整个丢掉强。 */
    if target != 0 && target != prev {
        /* **前台锁**：`SetForegroundWindow` 只对"当前拥有前台的进程 / 刚收到过用户
           输入的进程"放行。长截图里用户已经很久没点窗口了，系统会直接拒绝（返回 0）——
           真机实测：被拒之后页面**一格都不动**，日志照样 `inj=ok`（事件进队了，
           只是落在未激活窗口上）。
           经典破解：先模拟按一下 Alt（系统认为"用户即将切换窗口"，临时放开前台锁），
           设完前台立刻松开。不按这一下，`AttachThreadInput` 那条兜底在这台机器上
           也无效（实测三次，页面 0 像素变化）。 */
        unsafe { keybd_event(0x12 /* VK_MENU */, 0, 0, 0) };
        let ok = unsafe { SetForegroundWindow(target) };
        unsafe { keybd_event(0x12, 0, 0x0002 /* KEYEVENTF_KEYUP */, 0) };
        if ok == 0 {
            let tid_cur = unsafe { GetCurrentThreadId() };
            let tid_tgt = unsafe { GetWindowThreadProcessId(target, std::ptr::null_mut()) };
            if tid_tgt != 0 && tid_tgt != tid_cur {
                unsafe {
                    AttachThreadInput(tid_cur, tid_tgt, 1);
                    SetForegroundWindow(target);
                    /* 成对解挂：漏了会让两个线程永久共享输入状态（Esc 会串味）。 */
                    AttachThreadInput(tid_cur, tid_tgt, 0);
                }
            }
        }
        /* 60ms：等激活**真正生效**再注入（对方要处理 `WM_ACTIVATEAPP` /
           `WM_SETFOCUS` 才真正成为前台）。真机对照：已激活 251659 像素差异、
           未激活 0。 */
        unsafe { Sleep(60) };
    }
    /* ④ 搬光标 + 真注入。搬光标这一步是 Chromium 认不认的关键
       （它靠 `GetCursorPos` 决定"滚哪个子控件"，不看 lParam 里的坐标），不能省。
       洞已经把命中测试穿透给底下窗口，所以这一记不会回到我们身上。 */
    SetCursorPos(sx, sy);
    let inp = Input {
        type_: INPUT_MOUSE,
        _pad: 0,
        mi: MouseInput {
            dx: 0,
            dy: 0,
            /* 向下一格。符号与 `WM_MOUSEWHEEL` 同一个口径（负 = 向下） */
            mouse_data: (-120i32) as u32,
            flags: MOUSEEVENTF_WHEEL,
            time: 0,
            /* 身份标记：这一记若被我们自己收下，`wnd_proc` 靠它认出来并吃掉
               （见 `INJECT_TAG`；**不能**靠"非零"判断，触摸/驱动都带自己的值） */
            extra_info: INJECT_TAG,
        },
    };
    /* 事件进系统队列就算"交付"了，剩下的由 RIT 线程按"当前光标位置 + 当前窗口树"
       异步派发 —— 我们这边没有任何状态需要"多保持一会儿"（那一整套正是 0.6.14
       的样式事故）。 */
    let sent = SendInput(
        1,
        &inp as *const Input,
        std::mem::size_of::<Input>() as i32,
    );
    /* 150ms：等注入的事件真正**进队并派发出去**，再动前台。
       抢在前面还焦点的话，RIT 线程可能在我们已经收回前台之后才派发，
       事件就落到"已经失活"的窗口上 —— 白滚一次，日志照样 `inj=ok`。
       20ms 在真机上不够：实测出现过"注入成功、页面没动"（还焦点太早，
       Chromium 的滚动启动被 `WM_KILLFOCUS` 打断）。150ms 覆盖滚动启动，
       代价是每滚多 130ms（长截图本来就是慢操作）。 */
    /* ④ 这里**故意不还前台**（0.6.16 真机教训）：`WM_KILLFOCUS` 会把 Chromium 刚
       启动的滚动动画**取消掉**，于是"注入了、页面也动了半格、又弹回原位"，
       日志照样 `inj=ok changed=0`。还给覆盖层这件事统一放在 `long_scroll` 的收尾
       （抓帧结束之后）—— 那时滚动已经落地，失活不会回滚。
       这 400~900ms 内前台在目标窗口上，`Esc` 会落到对方身上；长截图本来就要求
       "滚完再操作"，这个窗口期是可接受的代价（注释写在这里免得以后当 bug 修）。 */
    sent
}

/// 单测里**什么都不做**：真注入会把跑测试那台桌面上的光标搬走、还把用户的
/// 页面滚一下（`SendInput` 是系统级输入，不认"这是测试"）。
///
/// 返回 0（= 一条都没注入）而不是 1：测试构建里"主路径没生效"才是事实，
/// 这样 `long_roll_and_grab` 的兜底分支在单测里也会被走到，覆盖更全。
#[cfg(test)]
unsafe fn long_scroll_target(_sx: i32, _sy: i32) -> u32 {
    0
}

/// 单测里**什么都不做**：转发滚轮会把跑测试那台桌面上用户正在看的窗口滚走。
#[cfg(test)]
unsafe fn long_post_scroll(_sx: i32, _sy: i32) {}

// 单测的**假帧注入队列**：`LongGrab` 一轮可能连抓两张（判"停稳了没有"），
// 所以注入点必须是队列 —— 单槽喂不出"连续两次一样 = 这一滚没生效"那条路径。
// 取一张少一张；队列空了就等于"抓屏失败"。
//
// 用 **thread_local** 而不是 `static Mutex`：cargo 默认多线程跑用例，
// 全局槽会被别的用例顺手取走（偶发红），thread_local 天然一用例一份。
//
// 这里是 `//` 不是 `///`：rustdoc 不为 `macro` 调用生成文档，写成 `///`
// 只会换来一条 `unused doc comment` 警告（测试构建里）。
#[cfg(test)]
thread_local! {
    static LONG_TEST_SHOT: std::cell::RefCell<Vec<screen::Shot>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// **已经持有 CTX 锁时**用它（工具栏点击 / WM_KEYDOWN 都在锁内）。
/// 之前这些路径直接调 `deliver()`，而 `deliver` 内部又 `CTX.lock()` ——
/// std::sync::Mutex 不可重入，于是**整条 UI 线程死锁**：用户看到的就是
/// "Ctrl+C / Ctrl+S 按了没反应"「点复制按钮没反应」（0.3.0 的真实 bug）。
///
/// AM-0003：函数体原样搬进 `deliver_from`，这里只留一个转发壳 ——
/// 现有 5 个调用点（中键、四个 `if ctrl` 键位、主条 `copy/save/pin`、菜单命中）**一个都不用改**。
fn deliver_to(c: &mut Ctx, action: &str) {
    deliver_to_target(c, action, None);
}

/// `target` = 目标板 key（只有 `board` 会用到），`from` 只进日志。
fn deliver_to_target(c: &mut Ctx, action: &str, target: Option<&str>) {
    deliver_from(c, action, target, None);
}

fn deliver_from(c: &mut Ctx, action: &str, target: Option<&str>, from: Option<&str>) {
    /* ★ **交付前先把长截图这层收干净**（0.6.17）：长截图期间挂着鼠标钩子 + 穿透样式，
       而交付有三条入口（工具栏 / 键盘快捷键 / 钩子转来的中键贴图），**只有**工具栏那一条
       会经过 `exit_long`。漏掉的话进程里会留着一个全局鼠标钩子 —— 用户交付完截图、
       回到桌面，发现**整个系统的鼠标按键都不能用了**。
       `exit_long` 幂等且不碰 `long_shot`（那张图正是下面要交付的东西）。 */
    if c.long_on || c.long_live {
        c.exit_long();
    }
    /* 埋点：按下生效的时刻（与 `am_snip_finish` 里的 `snip_*` 同一时钟） */
    crate::perf_tick("snip", "press");
    let sel = c.sel.unwrap_or([0, 0, c.w, c.h]);
    if sel[2] < 4 || sel[3] < 4 {
        return;
    }
    /* 交付前把画面重算成「冻结图（选区外压暗）+ 标注」，**不带选区框**。
       `c.bits` 是屏幕上的合成结果，里面有 2px 蓝框、四角 9×9 的白色把手、
       尺寸标签和工具栏 —— 直接裁剪的话这些全都跟着进 PNG。截图贴图四周
       那圈"边框"就是这么来的（owner 2026-11-19 反复报的那个）。
       重放标注用的是 `c.ops`，所以箭头/文字/涂鸦一个都不少。 */
    c.fill_base();
    c.draw_ops();
    /* 0.4.24 多框选：活动块若还没进集合（Ctrl+A / 移动 / 缩放路径），先入集合。
       之后要么单块（行为与老版本逐字节一致），要么多块纵向拼成一张。 */
    if !c.areas.contains(&sel) {
        c.areas.push(sel);
    }
    /* `target` 只在 `board` 这一条上有值。为 None 时字段就是 None ——
       四条老去向的 `Done` 与改动前逐字段相同（只多了两个恒为 None 的字段）。 */
    let tgt = target.map(|t| t.to_string());
    let frm = from.map(|f| f.to_string());
    /* ⑤ **长截图优先**：只要滚过（`long_shot` 有内容），交付的就是那张长图，
       而不是当前选区在屏幕上的那一块。它走的是**同一条** `Done` 路径
       （复制 / 保存 / 贴图 / 加到灵感板 四个去向都从这里出去），所以不需要
       在 `main.rs` 的 `am_snip_finish` 里加任何分支。
       贴图落点用取样矩形的左上角 + 长图自己的尺寸（高度已经变长了，
       不能照选区高度贴，否则贴上去会被拉扁）。 */
    if let Some(png) = c.long_png() {
        let (w, h) = c
            .long_shot
            .as_ref()
            .map(|l| (l.w, l.h))
            .unwrap_or((sel[2], sel[3]));
        let at = if c.long_rect[2] > 0 {
            c.long_rect
        } else {
            sel
        };
        c.done = Some(Done {
            action: action.to_string(),
            png,
            place: [at[0] as f64, at[1] as f64, w as f64, h as f64],
            target: tgt,
            from: frm,
        });
        return;
    }
    if c.areas.len() <= 1 {
        if let Some(png) = crop_png(c, sel) {
            c.done = Some(Done {
                action: action.to_string(),
                png,
                place: [sel[0] as f64, sel[1] as f64, sel[2] as f64, sel[3] as f64],
                target: tgt,
                from: frm,
            });
        }
    } else {
        /* ⑥ 多块交付：按 `Tab` 切出来的方向拼成**一张**（间距 0、重叠不裁，
           见 `stack_blocks`）。顺序在 `stack_blocks` 内部按阅读顺序排，
           这里只负责去重 + 去抖（`dedup` 要有序，所以先按同一把键排一遍）。 */
        let mut rs = c.areas.clone();
        match c.stack_dir {
            StackDir::Vertical => rs.sort_by_key(|r| (r[1], r[0])),
            StackDir::Horizontal => rs.sort_by_key(|r| (r[0], r[1])),
        }
        rs.dedup();
        if let Some((png, w, h)) = crop_png_stack_dir(c, &rs, c.stack_dir) {
            /* 贴图位置：落在**第一块**的左上角，尺寸就是拼好的图 —— 不能再按包围盒，
               拼接后长/宽变了，照包围盒贴会被拉变形。 */
            let first = rs[0];
            c.done = Some(Done {
                action: action.to_string(),
                png,
                place: [first[0] as f64, first[1] as f64, w as f64, h as f64],
                target: tgt,
                from: frm,
            });
        }
    }
    /* 交付失败（写盘出错等）时窗口还开着，把选区框补回来，别让用户看着一块没有框的画面。 */
    if c.done.is_none() {
        c.draw_sel();
    }
}

fn deliver(action: &str) {
    let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = g.as_mut() {
        deliver_to(c, action);
    }
}

/* ---------------- 事件 ---------------- */

unsafe fn on_mouse(down: bool, x: i32, y: i32) {
    let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = g.as_mut() else { return };
    if down {
        /* 光标位置 + 手势状态：放大镜跟手、单击截窗都靠这两个字段。
           `win_hit` 在按下的这一刻就清掉（owner 要求：进入拖拽/按下后不许留高亮残影）。 */
        c.mouse = Some((x, y));
        c.moved = false;
        c.press_win = None;
        /* AM-0004 按下态：**只记"按在哪一格"，不参与任何分派** ——
           命中/交付仍走下面原有的分支，所以行为零变化。
           必须放在 `press_win = None` 之后、`had_hit` **之前**，且不能落在任何 return 之后：
           放错位置的症状是"某些按钮没有按下态"，而没有任何测试能抓到（`press` 不进命中）。 */
        c.press = c
            .bar_hit(x, y)
            .filter(|i| !matches!(c.bar_item(*i), BarKind::Sep));
        let had_hit = c.win_hit.take().is_some();
        /* 有些按下分支会直接 return（拖把手 / 移动选区），不在这里补一帧的话，
           屏幕上会留着"按下前的窗口高亮框"，看起来像卡住。
           AM-0004：按下态也要这一帧 —— 与既有的合并成一次 `render()`，不额外多画。 */
        if had_hit || c.press.is_some() {
            c.render();
        }
        /* 正在输入文字时，点屏幕任何地方 = 提交。
           以前只有 Enter 能提交，用户习惯性去点下一个工具，文字就卡在编辑框里。 */
        if c.editor != 0 {
            c.commit_text();
            c.render();
        }
        /* ⓪ 内嵌取色面板（AM-C1）：它从二级条那颗色块上点出来，画在主条 / 二级条 /
           「更多」面板**之上**，所以命中判定排在最前 —— 否则点面板会穿透到底下的格子上
           （点色相条却顺手把工具换了，是最难查的一类）。 */
        let color_was_open = c.color_open;
        if c.color_open && c.color_panel[2] > 0 {
            if let Some(part) = c.color_part_at(x, y) {
                /* 按下即取值（不是等拖动），然后由 `on_move` 跟手；`color_drag` 定死改哪一维 */
                c.color_drag = Some(part);
                c.color_apply_at(part, x, y);
                c.render();
                return;
            }
            if let Some(col) = c.color_preset_at(x, y) {
                c.color_set_rgb(col);
                /* 点预设格 = 用户已经拿到确定的值 → 选完就收。
                   在方块/色相条上拖出来的颜色则**不收面板**（用户常常要连着对比几下）。 */
                c.close_color_panel();
                c.render();
                return;
            }
            if inside(c.color_panel, x, y) {
                /* 落在内距 / 缝 / hex 文本上：吃掉，别顺手在选区里画一笔 */
                return;
            }
            /* 点在外面 = 收起，然后继续往下分派（这一下不该被吞掉） */
            c.close_color_panel();
            c.render();
        }
        /* ① 下拉浮层（字体 / 字号）：它挂二级条下面，**优先于二级条**命中 ——
           否则点列表里的项会穿透到二级条那一格上（把下拉又"点开"一次）。 */
        if c.drop.is_some() {
            if let Some(i) = c.drop_hit(x, y) {
                c.drop_apply(i);
                c.render();
                return;
            }
            if inside(c.drop_rect, x, y) {
                /* 落在内距上：吃掉，别顺手在选区里画一笔 */
                return;
            }
            /* 点在外面 = 收起，然后继续往下走（这一下不该被吞掉） */
            c.drop = None;
            c.drop_hover = None;
            c.render();
        }
        /* ①-b 「更多」面板：与下拉同一套纪律 —— **优先命中**（它叠在二级条/主条之上），
           点在行上 = 选工具；点在面板内距/缝上 = 吃掉；点在外面 = 收起后继续分派。 */
        let more_was_open = c.more_open;
        if more_was_open {
            if let Some(i) = c.more_hit(x, y) {
                c.more_apply(i);
                return;
            }
            if inside(c.more, x, y) {
                return;
            }
            c.more_open = false;
            c.more_row = None;
            c.render();
        }
        /* ② 二级选项条：它紧贴主条下方，而它的色板正压在主条第 12 格下面 ——
           **必须先判**，否则点色板会穿透到主条上（点到"贴图"）。
           落在条内但落在缝上也要"吃掉"，不然会顺手在选区里画一笔。 */
        if c.has_sel() && c.subbar[2] > 0 && inside(c.subbar, x, y) {
            if let Some(k) = c.subbar_hit(x, y) {
                match k {
                    /* 笔尖格：马赛克/模糊时它是"笔刷 / 拖矩形"的切换（实拍那格有笔尖图标
                       = 涂抹式）；其它工具上它只是笔尖预览，点了不动。 */
                    SubKind::Tip => {
                        if matches!(c.tool, Tool::Mosaic | Tool::Blur) {
                            c.brush = !c.brush;
                        }
                    }
                    /* 分隔线与数值格点了不动 */
                    SubKind::Sep | SubKind::Value => {}
                    SubKind::Fill => {
                        if c.tool == Tool::Eraser {
                            /* 橡皮擦这一格是"大小"：点一下在 4 档里轮换（5 / 11 / 17 / 23）。
                               用**独立字段** `eraser_r`：和 `width` 混用的话，调完橡皮大小
                               会把形状的线宽一起改掉（两个不同的东西共用一个旋钮）。 */
                            /* 端点走 `ERASER_R_MIN` / `ERASER_R_MAX`：笔尖预览
                               （`tip_diameter`）按同一个区间归一化，写死字面量的话
                               改档位就会静默让预览重新饱和。 */
                            c.eraser_r = if c.eraser_r >= ERASER_R_MAX {
                                ERASER_R_MIN
                            } else {
                                (c.eraser_r + 6).min(ERASER_R_MAX)
                            };
                        } else {
                            c.fill = !c.fill;
                        }
                    }
                    SubKind::Shape(t) => {
                        /* 点形状按钮 = 既切"当前形状"也切当前工具（实拍就是这样） */
                        c.shape = t;
                        c.tool = t;
                    }
                    /* owner ③：两格各管一端，点一下在「箭头 / 无 / 圆头 / 平头」里走一格。
                       格子里画的永远是**当前档**（见 `draw_subbar` 的 `SubKind::ArrowStyle`），
                       再加一句光标旁的小提示 —— 图形只有 20px，文字才说得清"现在选的是哪一档"。 */
                    SubKind::ArrowStyle(s) => {
                        if s == 0 {
                            c.arrow_head = c.arrow_head.next();
                            let msg = format!("头：{}", c.arrow_head.label());
                            c.show_notice_near(msg, x, y, WIDTH_NOTICE_MS);
                        } else {
                            c.arrow_tail = c.arrow_tail.next();
                            let msg = format!("尾：{}", c.arrow_tail.label());
                            c.show_notice_near(msg, x, y, WIDTH_NOTICE_MS);
                        }
                    }
                    SubKind::MosaicCell => c.mosaic_blur = !c.mosaic_blur,
                    SubKind::Slider => {
                        if let Some(r) = c.sub_rect(SubKind::Slider) {
                            c.strength = c.slider_value(r, x).clamp(1, 10);
                            /* 按住不放可以继续拖（`on_move` 里按这个标志跟手） */
                            c.slider_drag = true;
                        }
                    }
                    SubKind::Bold => c.bold = !c.bold,
                    SubKind::Italic => c.italic = !c.italic,
                    /* 字号：A 钮与数值框都打开**同一个**真下拉（实拍两处都能点开） */
                    SubKind::SizeA | SubKind::FontSize => {
                        /* 再点一次同一个框 = 收起（否则"点开"那一下会先被上面的
                           "点外部关闭"收掉、又被这里重新打开，看着像点不动） */
                        if c.drop == Some(DropKind::Size) {
                            c.drop = None;
                            c.drop_hover = None;
                        } else {
                            c.drop = Some(DropKind::Size);
                            c.drop_hover = Some(c.text_sel.min(TEXT_SIZES.len() - 1));
                        }
                    }
                    /* 字体：真下拉（5 个候选竖排），同样支持再点收起 */
                    SubKind::Font => {
                        if c.drop == Some(DropKind::Font) {
                            c.drop = None;
                            c.drop_hover = None;
                        } else {
                            c.drop = Some(DropKind::Font);
                            c.drop_hover = Some(c.font.min(FONTS.len() - 1));
                        }
                    }
                    /* 当前色大色块（右下角彩虹三角）= **内嵌取色面板**的开关。
                       老行为是只登记 `color_req`，出去弹 Windows 系统取色器（整屏隐藏
                       再闪回来），owner 说"很割裂" —— 现在就在这张画面上开一块面板。

                       开合用**捕获值** `color_was_open`（这一下点击之前开没开），
                       不能用当前值：如果在面板外点了一下色块，上面 ⓪ 那段已经把面板
                       收掉了，读当前值会看到 false → 又开一次，表现就是"点了没反应"。 */
                    SubKind::Swatch => {
                        if color_was_open {
                            c.close_color_panel();
                        } else {
                            c.open_color_panel();
                        }
                    }
                    SubKind::Palette => {
                        if let Some(r) = c.sub_rect(SubKind::Palette) {
                            if let Some(col) = c.palette_at(r, x, y) {
                                c.color = col;
                            }
                        }
                    }
                }
                c.render();
            }
            return;
        }

        /* 二级面板（「加到灵感板」的板列表）**优先命中**：它叠在其它浮层之上，
           先判它才不会出现"想点板名、结果点到了底下的东西"（#49/#50 的形态）。 */
        if let Some(j) = c.sub_hit(x, y) {
            let pick = c.targets.get(j).cloned();
            c.sub_open = None;
            c.sub_hover = None;
            c.menu_open = false;
            c.menu_hover = None;
            if let Some(t) = pick {
                /* D-2：action 用共享常量 —— 与 `main.rs::am_snip_finish` 的 match 模式同源，
                   写错在编译期就不成立。`from` 只进日志（区分"点菜单"和"按 Ctrl+B"）。 */
                deliver_from(c, ACTION_TO_BOARD, Some(t.key.as_str()), Some("menu"));
            }
            c.render();
            if c.done.is_some() {
                PostQuitMessage(0);
            }
            return;
        }
        /* 下拉菜单：命中条目就交付 / 展开二级；点在菜单外则收起（不吞这一下，继续往下走） */
        if let Some(i) = c.menu_hit(x, y) {
            match i {
                /* AM-0004：`0..=2` → `i < MENU_ITEMS.len()`。
                   **这是本轮最容易漏的一处**：漏了之后点「贴到桌面」（第 4 个位置）
                   会落进 `_ =>` 被当成二级入口 → 用户看到"点了贴到桌面，弹出一个板列表"，
                   **不报错、不崩、单测可能仍绿**（几何是对的，错的是分派）。
                   动作行本身的行为与改动前逐字节一致（仍是 `MENU_ITEMS[i].2`）。 */
                i if i < MENU_ITEMS.len() => {
                    let act = MENU_ITEMS[i].2;
                    c.menu_open = false;
                    c.menu_hover = None;
                    c.sub_open = None;
                    c.sub_hover = None;
                    deliver_to(c, act);
                    c.render();
                    if c.done.is_some() {
                        PostQuitMessage(0);
                    }
                }
                /* 第 5 个位置：二级入口。候选为空时**不静默**（AC-15 ②）：
                   置灰只是视觉，点下去要给一句能照做的话，且不关菜单、不交付。 */
                _ => {
                    if c.targets.boards.is_empty() {
                        c.show_notice(
                            "没有打开的灵感板：先在主窗右键标签打开一块板".to_string(),
                        );
                    } else if c.sub_open.is_some() {
                        c.sub_open = None;
                        c.sub_hover = None;
                        c.render();
                    } else {
                        c.sub_open = Some(i);
                        c.sub_hover = None;
                        c.render();
                    }
                }
            }
            return;
        }
        if c.menu_open {
            c.menu_open = false;
            c.menu_hover = None;
            c.sub_open = None;
            c.sub_hover = None;
            c.render();
        }
        // 主条：形状 箭头 铅笔 荧光笔 马赛克 文字 橡皮擦 ｜ 撤销 重做 ｜ 取消 贴图 保存 复制
        if let Some(i) = c.bar_hit(x, y) {
            match c.bar_item(i) {
                BarKind::Sep => {}
                BarKind::Tool(t) => c.bar_tool_click(t),
                BarKind::Act(a) => match a {
                    "undo" => {
                        if let Some(op) = c.ops.pop() {
                            c.redo.push(op);
                        }
                    }
                    "redo" => {
                        if let Some(op) = c.redo.pop() {
                            c.ops.push(op);
                        }
                    }
                    "copy" => {
                        /* 一格两用：右段 14px = 展开输出菜单（"复制到剪贴板 / 保存到截图库 /
                           另存为 PNG / 贴到桌面 / 加到灵感板"），左段 = 直接复制。 */
                        if c.copy_more_hit(x, y) {
                            c.menu_open = !c.menu_open;
                            /* 每次开合都清一次：否则重开时还留着上次那一行的高亮 */
                            c.menu_hover = None;
                        } else {
                            deliver_to(c, "copy");
                        }
                    }
                    "save" => deliver_to(c, "save"),
                    "pin" => deliver_to(c, "peek"),
                    /* 长截图专用格（只在 `LONG_BAR` 里出现）：结束滚动、回到普通截图，
                       **不丢长图**（`exit_long` 的定义）。**必须显式列出来** —— 落到
                       下面的 `_ =>` 会被当成"取消整个会话"，把用户滚了半天的长图扔掉。 */
                    "longdone" => c.exit_long(),
                    "more" => {
                        /* 展开扩展工具面板。**必须显式处理**：落进下面的 `_ =>`
                           会被当成"取消会话"（老 match 的兜底是 Done::cancel）。
                           再点一次 = 收起：用捕获值 `more_was_open`（这次点击之前
                           开没开），不能用当前值 —— 面板在上面"点面板外收起"
                           那一段里已经被关掉了。 */
                        c.more_open = !more_was_open;
                        c.more_row = None;
                    }
                    _ => c.done = Some(Done::cancel()),
                },
            }
            let finish = c.done.is_some();
            c.render();
            /* 交付/取消：必须让消息循环退出。以前工具栏这条路**漏了这一步**，
               表现就是"点了复制/保存，画面闪一下然后什么都没发生"。 */
            if finish {
                PostQuitMessage(0);
            }
            return;
        }

        /* ③ 点到别处：下拉菜单收起（选区手势照常开始）。
           二级条**不在这里收** —— 它跟着当前工具常驻，不是"点外面就关"的浮层。 */
        if c.menu_open {
            c.menu_open = false;
            c.menu_hover = None;
            c.sub_open = None;
            c.sub_hover = None;
            c.render();
        }
        /* ⑤ **长截图模式下不许改选区**（owner：「打开长截图后不可再截取多个不一样的窗口」）：
           · 只放行上/下两条边（`handle_hit` 的 4 / 5）—— 那是"纵向增长"；
           · 其余任何落点（新框选 / 移动整块 / 左右边 / 四角）一律拒绝并**说一句**，
             因为长图的取样矩形在 `enter_long` 那一刻就定死了，这里再改框，
             画面上的框和拼出来的图就对不上（用户会以为程序在乱拼）。 */
        if c.long_on {
            match c.handle_hit(x, y) {
                Some(4) | Some(5) => {}
                _ => {
                    /* 两种落点给两句不同的话：画标注 != 框选区，用户听到的应该是
                       "先结束再画"而不是"不能框选"（后者会让他以为程序坏了）。 */
                    let msg = if c.tool == Tool::Select {
                        "长截图模式下不能再框选别的区域（Esc 结束）"
                    } else {
                        "长截图模式下先按 Esc 结束，再标注"
                    };
                    c.show_notice(msg.to_string());
                    return;
                }
            }
        }
        if let Some(i) = c.handle_hit(x, y) {
            /* 选区一变，拼好的长图必然错位 → 作废并说明（见 `drop_long`） */
            c.drop_long();
            c.drag = Drag::Resize(i);
            c.sel0 = c.sel.unwrap_or([x, y, 0, 0]);
            c.anchor = (x, y);
            return;
        }
        if c.tool == Tool::Image && c.sel.is_none() {
            /* 没框选也能插：`insert_image_pending` 在 sel=None 时拿整屏当放置区。
               以前这段藏在 `if let Some(sel)` 里，没选区时点画布毫无反应。 */
            c.img_req = Some((x, y));
            c.preview = None;
            return;
        }
        if let Some(sel) = c.sel {
            if inside(sel, x, y) && c.tool == Tool::Select {
                /* 图片优先于「移动选区」：Select 点中图片本体 = 拖图片；点到图片
                   外面仍然是移动选区。两者共存，不需要先切一个"图片移动"模式。 */
                if let Some(i) = c.image_at(x, y) {
                    if let Op::Image(im) = &c.ops[i] {
                        c.img0 = [im.x, im.y, im.w, im.h];
                    }
                    c.sel_op = Some(i);
                    c.drag = Drag::MoveImg(i);
                    c.anchor = (x, y);
                    c.render();
                    return;
                }
                c.sel_op = None;
                c.drop_long();
                c.drag = Drag::MoveSel;
                c.sel0 = sel;
                c.anchor = (x, y);
                return;
            }
            /* 插入图片：单击画布只登记落点。系统选图对话框是**阻塞**的，
               这里还攥着 `CTX` 锁，绝不能弹 —— 交给 `wnd_proc` 在 `on_mouse`
               返回、锁释放之后再处理（见 `insert_image_pending`）。 */
            if c.tool == Tool::Image && inside(sel, x, y) {
                c.img_req = Some((x, y));
                c.preview = None;
                return;
            }
            if c.tool == Tool::Text {
            c.start_text(x, y);
            c.render();
            return;
        }
        /* 序号是"点一下放一个"，拖拽没意义（Snipaste 同款）。
           序号自动递增，撤销能整条撤掉（它就是一个普通 op）。 */
        if c.tool == Tool::Number && inside(sel, x, y) {
            let n = c.number_next;
            c.number_next += 1;
            c.ops.push(Op::Number(x, y, n, c.color));
            c.redo.clear();
            c.render();
            return;
        }
        /* 图章 / 贴纸同样是"点一下落一个"：拖拽对它没意义（参考稿 §5.4 的交互） */
        if matches!(c.tool, Tool::Check | Tool::Cross | Tool::Sticker) && inside(sel, x, y) {
            c.push_stamp(x, y);
            c.render();
            return;
        }
        if inside(sel, x, y) && c.tool != Tool::Select {
                c.drag = Drag::Draw;
                c.anchor = (x, y);
                c.cur = (x, y);
                c.pts = vec![(x, y)];
                return;
            }
        }
        /* 光标是不是落在**所有**已确认块之外（决定"开新块"还是"改老块"） */
        let outside_all = !c.areas.iter().any(|a| inside(*a, x, y));
        /* 选择工具点到**别的**已确认块里：把它切成活动块（能接着挪 / 拉把手 / 右键删）。
           没有这一步，第二块一框完第一块就"冻住"了 —— 只能右键删掉重框。 */
        if c.tool == Tool::Select && !outside_all {
            if let Some(a) = c.areas.iter().rev().copied().find(|a| inside(*a, x, y)) {
                c.drop_long();
                c.sel = Some(a);
                c.sel0 = a;
                c.drag = Drag::MoveSel;
                c.anchor = (x, y);
                c.render();
                return;
            }
        }
        /* 起点落在**所有已确认块之外** = 开一块新的（多框选，0.4.24）。
           不必先切回选择工具：框外本来没有别的用途（标注只能画在块内）。
           `sel0` 必须在这里重置 —— 收尾靠它认"这次动的是哪一块"，留着上一次
           缩放的原矩形，新框会把上一块原地覆盖掉（多框选定案前实测踩到）。 */
        if c.tool == Tool::Select || (!c.areas.is_empty() && outside_all) {
            c.drop_long();
            c.sel = Some([x, y, 0, 0]);
            c.sel0 = [x, y, 0, 0];
            c.drag = Drag::NewSel;
            c.anchor = (x, y);
            c.moved = false;
            /* 单击截窗的候选：按下时抓一次。抬起前若发生拖动（`moved`），这个候选作废。 */
            c.press_win = c.hover_window(x, y);
        }
    } else {
        /* 收尾要按**手势类型**分派（0.4.24 多框选）：以前 NewSel 与 Draw 共用一个分支、
           再回头看当前工具，于是"非选择工具在框外拖出的新块"会被当成画一笔。
           现在 NewSel 永远只改选区，Draw 永远只落一条标注。 */
        /* AM-0004：抬起就把按下态清掉并补一帧 —— 否则按下去的那一格会一直"按着"。
           只多这一帧（放下时已经画过按下态），不新增逐帧开销。
           AM-C1：取色面板的拖拽同样在抬起时结束。`take()` 必须先取到局部变量 ——
           写成 `c.press.take().is_some() || c.color_drag.take().is_some()` 的话，
           前一项为真时 `||` 短路，`color_drag` 就永远清不掉（松手后还跟着鼠标变色）。 */
        let color_drag_done = c.color_drag.take().is_some();
        if c.press.take().is_some() || c.slider_drag || color_drag_done {
            c.slider_drag = false;
            c.render();
        }
        c.mouse = Some((x, y));
        let d = c.drag;
        match d {
            Drag::NewSel => {
                /* 单击（位移 < CLICK_SLOP）= 截"光标下那个窗口"：直接拿它的矩形当选区，
                   选区一出来工具栏就跟着出现，后面和自由框选完全同一条链路。
                   拖动超过阈值 = 老行为，自由框选。 */
                if !c.moved {
                    match c.press_win.take() {
                        Some(wr) => {
                            c.sel = Some(wr);
                            c.sel0 = wr;
                        }
                        None => c.sel = c.areas.last().copied(),
                    }
                    c.preview = None;
                } else {
                    let r = norm4(c.anchor, (x, y));
                    /* 太小的框不算一块：把活动块还给集合里最后一块，
                       工具栏和 HUD 不会因为"手抖点了一下"整条消失。 */
                    c.sel = if r[2] > 3 && r[3] > 3 {
                        Some(r)
                    } else {
                        c.areas.last().copied()
                    };
                    c.preview = None;
                }
            }
            Drag::Draw => {
                let a = c.anchor;
                let b = (x, y);
                let pts = c.pts.clone();
                if let Some(op) = c.make_op(a, b, &pts) {
                    c.ops.push(op);
                    c.redo.clear();
                }
                c.preview = None;
            }
            Drag::MoveSel => {
                let (dx, dy) = (x - c.anchor.0, y - c.anchor.1);
                let mut r = c.sel0;
                r[0] += dx;
                r[1] += dy;
                c.sel = Some(r);
            }
            Drag::Resize(i) => {
                /* 几何只有 `resize_sel` 一份（预览和落库必须逐像素一致） */
                let r = resize_sel(c.sel0, i, c.anchor, (x, y));
                if r[2] > 6 && r[3] > 6 {
                    c.sel = Some(r);
                }
            }
            _ => {}
        }
        c.drag = Drag::None;
        /* 活动选区 ↔ 块集合同步（0.4.24 多框选）：
           · 新拖出来的块（sel0 是起点，匹配不到集合）→ 入集合
           · 移动 / 缩放过的块（sel0 = 改动前的矩形）→ 原地替换
           **只认改选区的三种手势**：画标注也跑这段的话，`sel0`（上一次缩放留下的）
           会把某一块替换成本次选区，属于典型的"改了 A 坏了 B"。 */
        if matches!(d, Drag::NewSel | Drag::MoveSel | Drag::Resize(_)) {
            if let Some(s) = c.sel {
                match c.areas.iter().position(|&a| a == c.sel0) {
                    Some(i) => c.areas[i] = s,
                    None => {
                        if !c.areas.contains(&s) {
                            c.areas.push(s);
                        }
                    }
                }
            }
        }
        if let Some(op) = c.ops.last() {
            let _ = op.bbox();
        }
    }
    c.render();
}

unsafe fn on_move(x: i32, y: i32) {
    let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = g.as_mut() else { return };
    /* 放大镜跟着光标走：每移动一像素都要重画一帧。用 `painted` 收口，
       保证一次 mousemove 最多 render 一次（整屏重绘 4~8ms，翻倍会掉帧）。 */
    c.mouse = Some((x, y));
    let mut painted = false;
    /* 取色面板的拖拽：按下时定了改哪一维（SV 方块 / 色相条），这里逐帧跟手。
       **不判落点是否还在面板内** —— `sv_at` / `hue_at` 自己夹取，拖出去继续拖是
       取色器的常规手感（拖到边上就停在端点，而不是"手一滑颜色就不动了"）。 */
    let mut color_idle = false;
    if let Some(part) = c.color_drag {
        /* 判据存**颜色 + 手柄位置**两份：只比颜色的话，在"明度 = 0"那一行横向拖时
           RGB 恒为黑（怎么拖都是 0x000000），而取色环本该跟着走 —— 只看颜色会让
           手柄冻成一尊雕像。 */
        let before = (c.color, c.hsv_now());
        c.color_apply_at(part, x, y);
        if c.color != before.0 || c.hsv_now() != before.1 {
            c.render();
            painted = true;
        } else {
            /* 夹取生效之后（拖到端点还在拖、或在同一像素里抖）颜色与手柄都没动，
               这一支不重绘。置 `color_idle` 让末尾那句兜底重绘也放过这一帧 ——
               理由见那里。 */
            color_idle = true;
        }
    }
    /* 拖强度滑块：按下时置 `slider_drag`，这里跟手改值（抬起来才清） */
    if c.slider_drag {
        if let Some(r) = c.sub_rect(SubKind::Slider) {
            let v = c.slider_value(r, x).clamp(1, 10);
            if v != c.strength {
                c.strength = v;
                c.render();
                painted = true;
            }
        }
    }
    if c.update_bar_hover(x, y) {
        c.render();
        painted = true;
    }
    /* 下拉里的悬停：几何与点击同源（`drop_hit`） */
    if c.drop.is_some() {
        let dh = c.drop_hit(x, y);
        if dh != c.drop_hover {
            c.drop_hover = dh;
            c.render();
            painted = true;
        }
    }
    /* 「复制 ▾」下拉的悬停：它挂在条下方，坐标不落在 bar/subbar 上，所以单独记
       `menu_hover`（`menu_hit` 里已经排掉了 1px 缝隙，和点击用的是同一套几何）。 */
    let mh = c.menu_hit(x, y);
    if mh != c.menu_hover {
        c.menu_hover = mh;
        c.render();
        painted = true;
    }
    /* 「加到灵感板」的二级面板悬停：几何与点击同源（`sub_hit`），
       不然会出现"看着指到了、点下去是另一块板"。 */
    let sh = c.sub_hit(x, y);
    if sh != c.sub_hover {
        c.sub_hover = sh;
        c.render();
        painted = true;
    }
    /* 窗口识别：拖拽中一律不识别（按下那一刻已经清空高亮，避免"上一个悬停框"残留）。 */
    let wh = if matches!(c.drag, Drag::None) {
        c.hover_window(x, y)
    } else {
        None
    };
    if wh != c.win_hit {
        c.win_hit = wh;
        c.render();
        painted = true;
    }
    match c.drag {
        Drag::NewSel => {
            /* 拖出阈值就标记为"真拖拽"，抬起时不再当成单击截窗 */
            if (x - c.anchor.0).abs() > CLICK_SLOP || (y - c.anchor.1).abs() > CLICK_SLOP {
                c.moved = true;
            }
            c.sel = Some(norm4(c.anchor, (x, y)));
            c.render();
            painted = true;
        }
        Drag::Draw => {
            c.cur = (x, y);
            /* 橡皮擦不再"删 op"，而是和铅笔一样攒笔迹 —— `make_op` 会给出一条
               `Op::Erase`（按像素还原），预览与落库走同一条路。 */
            c.pts.push((x, y));
            let pts = c.pts.clone();
            c.preview = c.make_op(c.anchor, (x, y), &pts);
            c.render();
            painted = true;
        }
        Drag::MoveImg(i) => {
            let (dx, dy) = (x - c.anchor.0, y - c.anchor.1);
            let (nx, ny) = (c.img0[0] + dx, c.img0[1] + dy);
            if let Some(Op::Image(im)) = c.ops.get_mut(i) {
                im.x = nx;
                im.y = ny;
            }
            c.render();
            painted = true;
        }
        Drag::MoveSel | Drag::Resize(_) => {
            // 复用 up 里的逻辑：这里直接算
            let sel0 = c.sel0;
            let anchor = c.anchor;
            let mut r = sel0;
            match c.drag {
                Drag::MoveSel => {
                    r[0] = sel0[0] + (x - anchor.0);
                    r[1] = sel0[1] + (y - anchor.1);
                }
                Drag::Resize(i) => {
                    /* 与抬起落库同一份几何（`resize_sel`）—— 预览和松手结果不许差一像素 */
                    r = resize_sel(sel0, i, anchor, (x, y));
                }
                _ => {}
            }
            if r[2] > 6 && r[3] > 6 {
                c.sel = Some(r);
                c.render();
                painted = true;
            }
        }
        _ => {}
    }
    /* 没走过任何需要重绘的分支：仍然要重画 —— 否则放大镜不跟手。
       **唯一的例外**：`color_idle` 且光标此刻压在 UI 上（面板 / 主条 / 二级条 / 卡片）。
       那一帧与上一帧逐像素相同 —— 放大镜在 `over_ui` 上本来就不画（`loupe_rect` 返回
       None）、窗口高亮在 UI 上也不更新（`hover_window` 同样先问 `over_ui`），
       没有任何可见的东西变了。拖到端点继续拖是最高频的那一类事件（用户会一直往外顶），
       每一帧白扔 6ms 就是快速拖动时的掉帧来源。

       ## ⚠ 硬约束：`c.over_ui(x, y)` 这一项是**承重**的，不许拿掉
       它保证"被跳过的那一帧确实没有任何依赖光标的东西要画"。现在这条成立，是因为
       `self.mouse` 全文件只有三个消费者（`loupe_rect` / `color_text` / `draw_loupe`），
       而三个都先过 `loupe_rect()` 的 `over_ui` 闸门 —— 压在 UI 上时它们全部返回 None。

       所以：**以后任何新增的、贴光标绘制但不过 `over_ui` 的视觉（新的跟随式提示、
       光标旁的小徽标、局部高亮…），都会把这个"跳帧"变成"冻帧"** —— 症状是用户把
       取色点拖出面板、手还按着时，那个跟随物一直停在旧位置。加这类视觉时，
       要么让它也进 `over_ui`，要么在 `color_idle` 的判据里把它算进去。

       （`&& c.over_ui(x, y)` 被删掉时，`color_panel_drag_idles_after_clamping` 之外的
       用例抓不住 —— 这条只能靠断言 + 这句注释一起守。） */
    if !painted && !(color_idle && c.over_ui(x, y)) {
        c.render();
    }
    /* 提示条有截止时间就挂 20ms 计时器；到点由 WM_TIMER 落地 */
    if c.notice.is_some() {
        SetTimer(c.hwnd, 1, 20, 0);
    }
    /* 指针（AM-0006）：工具/状态刚变过（例如刚点了铅笔）而手没离开过屏幕时，
       系统不会自己再问一次 —— 必须在这里补。`sync_cursor` 内部比过缓存，
       只有"期望种类真的变了"才 `SetCursor`，逐帧移动不会闪。 */
    c.sync_cursor(x, y);
}

/// 主动重算一次指针（AM-0006）。
///
/// 用在"工具刚变、鼠标一动没动"的场合：点主条某一格、按工具字母键、抬起鼠标之后。
/// 这些路径走完 `on_mouse` / `WM_KEYDOWN` 时 `CTX` 锁已经放开，所以这里自己拿一次 ——
/// 和 `on_move` 里那句是同一条判据（`sync_cursor` 只有一份实现）。
unsafe fn refresh_cursor(h: Hwnd) {
    /* WM_SETCURSOR 不带坐标，只能自己问一次 */
    let mut pt = PointI { x: 0, y: 0 };
    if GetCursorPos(&mut pt) == 0 {
        return;
    }
    ScreenToClient(h, &mut pt);
    let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = g.as_mut() {
        c.sync_cursor(pt.x, pt.y);
    }
}

/// 处理一次「插入图片」请求。由 `wnd_proc` 在 `on_mouse` 返回后调用 ——
/// 此刻 `CTX` 锁已经释放，才可以弹阻塞的系统选图框。
///
/// 顺序刻意写成「取请求（短暂持锁）→ 藏浮层 → 选图 → 解码（不持锁）→ 落 op」：
/// 对话框会阻塞到用户选完、解码可能几百毫秒，任何一段攥着锁都会让覆盖层假死。
///
/// 注意它**只**服务插入图片这一件事。「取色器」曾经也走同一套"藏窗口 → 弹框 →
/// 显窗口"的纪律（`pick_color_pending`），AM-C1 已经整条删掉 —— 取色器改成覆盖层里
/// 内嵌的 `draw_color_panel`，不阻塞、不藏窗口，所以这条纪律对它不再成立。
unsafe fn insert_image_pending(hwnd: Hwnd) {
    let req = {
        let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
        let Some(c) = g.as_mut() else { return };
        let Some((cx, cy)) = c.img_req.take() else { return };
        let area = c.sel.unwrap_or([0, 0, c.w, c.h]);
        Some(((cx, cy), area, img_cap_edge(c.w, c.h)))
    };
    let Some(((cx, cy), area, cap)) = req else { return };

    /* 覆盖层是整屏 topmost 的，不藏起来会把系统选图框压在下面 —— 表现又会是
       "点了没反应"。先 ReleaseCapture：不放开的话鼠标还归我们，对话框点不动。 */
    ReleaseCapture();
    ShowWindow(hwnd, 0 /* SW_HIDE */);
    let picked = rfd::FileDialog::new()
        .set_title("插入图片")
        .add_filter(
            "图片",
            /* 只列 `core` 里 `image` 真正编进来的解码器：AVIF 没开 feature，
               放进筛选器等于骗用户选到一个必然失败的格式。 */
            &["png", "jpg", "jpeg", "jfif", "bmp", "gif", "webp", "tif", "tiff", "ico", "tga"],
        )
        .pick_file();
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);

    let Some(path) = picked else {
        /* 取消：把冻结帧原样画回去（浮层刚被隐藏过，重新贴一次图） */
        let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.as_mut() {
            c.render();
        }
        return;
    };

    let res = am_core::imgops::load_bgra_fit(
        &path,
        area[2].max(1) as u32,
        area[3].max(1) as u32,
        cap,
    );

    let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = g.as_mut() else { return };
    match res {
        Ok((iw, ih, px)) => {
            let r = image_place(iw as i32, ih as i32, cx, cy, area);
            c.ops.push(Op::Image(ImgOp {
                x: r[0],
                y: r[1],
                w: r[2],
                h: r[3],
                px: std::sync::Arc::new(px),
            }));
            c.redo.clear();
            /* 插入即选中：接着就能拖、能 Delete，不用再点一下去"认领"它 */
            c.sel_op = Some(c.ops.len() - 1);
            c.render();
        }
        Err(e) => {
            /* 不崩、不吞：日志留一行给排查，画面上再给用户一句人话 */
            crate::log_runtime_opt(&format!("[snip] 插入图片失败 {}：{e}", path.display()));
            c.show_notice(format!("插入图片失败：{e}"));
        }
    }
}

unsafe extern "system" fn wnd_proc(h: Hwnd, msg: u32, w: usize, l: isize) -> isize {
    match msg {
        WM_LBUTTONDOWN => {
            SetCapture(h);
            on_mouse(true, lo(l), hi(l));
            /* `on_mouse` 返回时 `CTX` 锁已释放。插入图片要弹阻塞的系统选图框，
               只能放在这里，绝对不能留在 `on_mouse` 的持锁区间里。 */
            insert_image_pending(h);
            /* 刚点过主条 / 换过工具：指针要立刻跟上（鼠标没动，系统不会再问） */
            refresh_cursor(h);
            0
        }
        WM_LBUTTONUP => {
            on_mouse(false, lo(l), hi(l));
            ReleaseCapture();
            /* 拖完选区 / 画完一笔，指针该换一种（例如从十字变成四向箭头） */
            refresh_cursor(h);
            0
        }
        WM_MOUSEMOVE => {
            on_move(lo(l), hi(l));
            0
        }
        /* ---------- 指针（AM-0006） ----------
           系统在每次鼠标移动 / 按键之后都会发这条消息问"这里该用什么指针"，
           上一版没有这个分支，于是永远由窗口类的 `hcursor`（IDC_ARROW）决定 ——
           这就是 owner 说的"截图的时候没有十字"。

           **只在这里决定**：`WM_MOUSEMOVE` 里那一次只是补刷（工具刚变、手没动）。
           `l` 的低字是命中测试码，只有 HTCLIENT 归我们；其余（标题栏/边框/菜单）
           一律交回 `DefWindowProcW`，否则系统那套默认行为被我们截断。 */
        WM_SETCURSOR => {
            let hit = (l as usize) & 0xFFFF;
            if hit != HTCLIENT {
                return DefWindowProcW(h, msg, w, l);
            }
            let mut pt = PointI { x: 0, y: 0 };
            if GetCursorPos(&mut pt) == 0 {
                return DefWindowProcW(h, msg, w, l);
            }
            ScreenToClient(h, &mut pt);
            /* 句柄在锁内算完就先放锁：`DefWindowProcW` / `SetCursor` 都可能引发
               重入消息，攥着 `CTX` 去等就是死锁（`on_move` 的持锁区间同理）。 */
            let hcur = {
                let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                match g.as_mut() {
                    Some(c) => {
                        let k = c.cursor_kind_at(pt.x, pt.y);
                        /* 先记缓存：它表示"上一次设下去的是什么"，`sync_cursor` 靠它去重 */
                        c.cur_kind = k;
                        cursor_handle(k)
                    }
                    None => 0,
                }
            };
            if hcur == 0 {
                return DefWindowProcW(h, msg, w, l);
            }
            SetCursor(hcur);
            /* 吃掉：return 1 = "指针我已经管了"，交回 DefWindowProc 会被类光标覆盖 */
            1
        }
        /* 低级鼠标钩子抓到的"这一下"（见 `mouse_hook`）：钩子只负责记事件，
           **分派在这里做** —— 钩子回调是在我们自己的 UI 线程里被调的，那时线程可能
           正持有 `CTX` 锁（`long_live_tick` 全在锁内），在回调里再锁一次就是自死锁。 */
        WM_APP_LONGCLICK => {
            use std::sync::atomic::Ordering;
            let btn = HOOK_BTN.swap(0, Ordering::SeqCst);
            if btn == 0 {
                return 0;
            }
            let (sx, sy) = (
                HOOK_X.load(Ordering::SeqCst),
                HOOK_Y.load(Ordering::SeqCst),
            );
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = g.as_mut() {
                /* 只在长截图里生效：钩子摘得比这条消息晚一点点时（退出长截图那一瞬
                   刚好点了一下），这里必须自己判一次，不能盲信钩子的开关。 */
                if c.long_live && c.long_on {
                    match btn {
                        3 => c.long_middle_pin(),
                        _ => c.long_bar_click(sx, sy),
                    }
                }
            }
            0
        }
        /* 提示条到点消失的唯一落地口 */
        WM_TIMER => {
            /* ★ **长截图的手动滚动抓帧**：按 id 分派，绝不能落到下面那一支
               （id 1 是提示条的 20ms 计时器，把它当抓帧周期 = 每秒 50 次整屏
               `BitBlt`，机器直接卡死）。日志出锁之后再写，与滚轮分支同一条纪律。 */
            if w == LONG_TIMER {
                let mut pending: Vec<String> = Vec::new();
                {
                    let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(c) = g.as_mut() {
                        c.long_live_tick();
                        pending = std::mem::take(&mut c.long_log_pending);
                    }
                }
                for line in &pending {
                    crate::log_runtime_opt(line);
                }
                return 0;
            }
            let arm = {
                let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                match g.as_mut() {
                    Some(c) => {
                        if c.tick() {
                            c.render();
                        }
                        c.notice.is_some()
                    }
                    None => false,
                }
            };
            if !arm {
                KillTimer(h, 1);
            }
            0
        }
        /* 粗细：主条上不再有"粗细胶囊"，**滚轮就是它唯一的入口**（Snipaste 同款）。
           这里只做三件事：坐标换算、取 ticks、调 `wheel_at` ——
           分派判据全在 `wheel_at` 里（抽出去才能单测"三路互不串"）。
           `w >> 16` 是有符号的 delta（向下滚是负数），支持高精度滚轮的小格。 */
        WM_MOUSEWHEEL => {
            /* ★ **递归闩，必须放在最前面**（在坐标换算、日志、`wheel_at` 之前）。
               `long_scroll_target` 注入的那一记滚轮本该落到别的窗口（洞已经把命中测试
               让出去了）；但"悬停滚动"被系统设置关掉、或某些键鼠驱动把滚轮改投焦点窗
               时，它仍会被我们自己收下 —— 而那一刻 `CTX` 锁正被 `long_scroll` 握着。
               这里再进 `wheel_at` → `long_scroll` 会再锁一次 `CTX`，std 的 Mutex
               不可重入 → **整条 UI 线程自死锁**（界面永久冻住）。
               连日志都不打：`WHEEL_LOG_ONCE` 那一行要留给**用户真的动手**那一下，
               否则诊断时看到它反而会以为用户滚过。 */
            /* ★ **注入回声的判据，必须在最前面**（在闩、坐标换算、日志、`wheel_at` 之前）。
               `SendInput` 那一记滚轮要等我们回到消息循环才被派发，那时它才可能落到本窗
               （"悬停即滚动"被系统关掉时，滚轮按**焦点窗**投递，焦点窗就是我们；
               某些驱动 / 远程桌面也会把它同步回投）。
               认出它靠 `dwExtraInfo` 上的 `INJECT_TAG`：跟着事件走，不受队列停留时间影响。
               不挡住的话：这一记会再滚一格、再注入 → **无限滚动链**，而日志里
               `inj` 一路都是 ok，事后完全看不出来。
               吞掉时只累加计数（进 `[long]` 那行埋点），**不打** `WHEEL_LOG_ONCE` ——
               那一行要留给用户真手滚的那一下，否则诊断时容易误以为用户滚过。 */
            if unsafe { GetMessageExtraInfo() } as usize & 0xFFFF_FFFF == INJECT_TAG {
                {
                    /* 计数器只做诊断：`echo=0` = 注入的滚轮都落到点子上了；
                       `echo=1~2` = 回声偶发；`每滚都有` = 这台机器上有东西在改投滚轮。 */
                    let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(c) = g.as_mut() {
                        c.long_echo_n = c.long_echo_n.saturating_add(1);
                    }
                }
                return 0;
            }
            let injecting = {
                let g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                matches!(g.as_ref(), Some(c) if c.long_injecting)
            };
            if injecting {
                return 0;
            }
            let mut pt = PointI {
                x: lo(l),
                y: hi(l),
            };
            ScreenToClient(h, &mut pt);
            let delta = (((w >> 16) & 0xFFFF) as i16) as i32;
            let shift = GetKeyState(0x10) < 0;
            /* 本场第一条滚轮消息留一行日志（见 `WHEEL_LOG_ONCE` 的注释）
               —— 下次再报"滚轮没反应"时，这一行有没有就能定性。 */
            if !WHEEL_LOG_ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) {
                crate::log_runtime_opt(&format!(
                    "[snip] wheel first delta={delta} at client=({},{})",
                    pt.x, pt.y
                ));
            }
            let mut pending: Vec<String> = Vec::new();
            {
                let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = g.as_mut() {
                    /* 一格 = 120。高分辨率滚轮一次只报 15~60，**必须累加**：
                       直接按消息条数算一步的话，细粒度设备一滚就飞；
                       而"够 120 才算"又会让它永远凑不满。余量存在 `wheel_acc` 里。 */
                    let (ticks, rest) = wheel_ticks(c.wheel_acc, delta);
                    c.wheel_acc = rest;
                    if ticks != 0 {
                        c.wheel_at(pt.x, pt.y, ticks, shift);
                    }
                    /* 长截图的 `[long]` 埋点先**取走**，别在锁里写盘
                       （见 `long_log_pending` 的注释：`log_runtime` 每次都碰文件系统） */
                    pending = std::mem::take(&mut c.long_log_pending);
                }
            }
            /* 锁已放开：这时候才打日志（持锁不做 I/O） */
            for line in &pending {
                crate::log_runtime_opt(line);
            }
            0
        }
        WM_RBUTTONDOWN => {
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = g.as_mut() {
                if c.sel.is_some() {
                    /* ⑤ 删块 = 改选区：拼好的长图同样作废（理由见 `drop_long`） */
                    c.drop_long();
                    /* 0.4.24 多框选：右键 = **移除当前块**，其余块保留（继续加选）。
                       只删块不清标注是错的（owner 2026-11-21 报的"截图取消后，之前标记的
                       还在"）：箭头/框/文字画在整屏坐标系里，块没了它们照样画在压暗的
                       底图上。所以这里**连标注一起收**：包围盒碰不到剩下任何一块的 op
                       全部丢弃；把最后一块也移除时，等于"取消这次框选"，标注自然清空。 */
                    if let Some(cur) = c.sel {
                        c.areas.retain(|&a| a != cur);
                        let rest = c.areas.clone();
                        c.ops.retain(|op| rest.iter().any(|&a| overlap4(a, op.bbox())));
                        c.redo.clear();
                    }
                    /* ★ 最后一块也删掉 → **直接退出本次截图**。
                       上面那段注释一直是这么写的（"等于取消这次框选"），但实现只把选区清成
                       `None`、覆盖层和压暗层继续挂着。后果不是"少关一扇窗"这么简单：
                       用户以为右键＝返回/退出了，再按 F1 就被互斥挡回
                       「上一次截图还没结束」——他会直接判定"F1 坏了"（owner 2026-11-24 报的
                       就是这个；runtime.log 里 `hotkey snip FAIL 上一次截图还没结束` 是它的指纹）。
                       空手右键（没有选区）那条路本来就是直接 done=cancel，这里补齐成一致。 */
                    if c.areas.is_empty() {
                        c.done = Some(Done::cancel());
                        return 0;
                    }
                    /* 还有块就让它当活动块：整条工具栏不会因为"刚删掉一块"闪没 */
                    c.sel = c.areas.last().copied();
                    c.menu_open = false;
                    c.menu_hover = None;
                    c.sub_open = None;
                    c.sub_hover = None;
                    c.render();
                } else {
                    c.done = Some(Done::cancel());
                }
            }
            0
        }
        WM_MBUTTONDOWN => {
            deliver("peek");
            0
        }
        WM_KEYDOWN => {
            let ctrl = GetKeyState(0x11) < 0;
            let shift = GetKeyState(0x10) < 0;
            let mut close = false;
            /* 被 `esc_swallow` 丢掉的那一记 0x1B —— 只在**放锁之后**打日志（持锁不做 I/O）。
               这条分支正常情况下永远不进来：一旦真机日志里出现它，就是
               "同一记物理按键确实被投递了两次（补投 / 自动重复 / 队列里两条）"的铁证，
               下轮 E2E 不用再猜。 */
            let mut esc_replay = false;
            {
                let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = g.as_mut() {
                    /* ★ **长截图期间只留 Esc 与 Ctrl 组合**，其余单键一律吞掉。
                       长截图里鼠标已经被钩子独占、工具栏也只剩 5 格，这时按 "P" 换画笔、
                       按 Shift 切色值，用户既看不到反馈也理解不了；而 Ctrl+C / Ctrl+S /
                       Ctrl+P 恰恰是长图要用的三个出口，必须留着（owner 2026-12-03：
                       「哪些快捷键比如 ctrl+s 没法保存等，都没法使用」—— 那其实是
                       前台被点走、键全部投给了底下窗口；前台问题已由 `mouse_hook` 从根上
                       解决，这里再把"长截图用不到的键"挡掉，语义才干净）。 */
                    if c.long_on && !ctrl && w as u32 != 0x1B {
                        return 0;
                    }
                    match w as u32 {
                        /* Shift：RGB ↔ HEX。长按会连发 WM_KEYDOWN（lparam bit30=1），
                           只认第一次，否则文本会疯狂来回跳。 */
                        0x10 => {
                            if (l as usize & 0x4000_0000) == 0 {
                                c.hex = !c.hex;
                                c.render();
                            }
                        }
                        0x1B => {
                            /* 先关浮层，再谈退出：托盘/调色板/二级面板开着时 Esc 只收浮层。
                               **层级顺序（AM-C1 起）**：
                                 ① 内嵌取色面板 → ② 文字输入框 → ③ 长截图 → ④「更多」
                                 → ⑤ 下拉 → ⑥ 二级面板 → ⑦ 主菜单 → ⑧ 退出会话。
                               ① 是最上层的一块浮层（从二级条色块点出来的），所以最先收；
                               它排在 ② 之前 —— 反过来的话会出现"面板还开着、输入框先没了"。
                               ② 之后的顺序一个字没动：
                               二级面板**必须先收**（它比主菜单更靠上）：Esc 一下收二级、
                               再一下收菜单、第三下才退出会话 —— 与右键菜单的层级手感一致。
                               「更多」面板是这组浮层里**画在最上层**的，所以最先收。
                               **但文字输入框比一切浮层都"模态"**（E2E 用例 16 的真机 bug）：
                               它开着时按 Esc，用户要的是"收输入框"，不是"取消整个会话"。
                               判据只认状态（`editor != 0`）不认焦点 —— 自动化会把
                               WM_KEYDOWN 直接投给覆盖层窗口，焦点判断拦不住那一路。 */
                            if c.esc_closes_color_panel() {
                                /* AM-C1 新增的**第一档**：内嵌取色面板开着 → 只收面板，
                                   会话继续。排在输入框之前：面板是最近打开、画得最靠上的
                                   那一层，顺序反了会出现"面板还开着、输入框却先没了"。 */
                                c.render();
                            } else if c.esc_closes_editor() {
                                c.render();
                            } else if c.long_on {
                                /* ⑤ 长截图模式：Esc 只结束"还在滚"这件事 ——
                                   **不丢结果**（`long_shot` 留着，交付时照样用它），
                                   也不退出整个截图会话（用户还要按 Ctrl+C 才交付）。
                                   `exit_long` 内部会 `show_notice` → 自带一次重绘。 */
                                c.exit_long();
                            } else if c.more_open {
                                c.more_open = false;
                                c.more_row = None;
                                c.render();
                            } else if c.drop.is_some() {
                                /* 最上层先收：下拉 → 二级面板 → 菜单 → 退出会话 */
                                c.drop = None;
                                c.drop_hover = None;
                                c.render();
                            } else if c.sub_open.is_some() {
                                c.sub_open = None;
                                c.sub_hover = None;
                                c.render();
                            } else if c.menu_open {
                                c.menu_open = false;
                                c.menu_hover = None;
                                c.render();
                            } else {
                                /* 最后一档：退出会话。**唯一的出口是 `esc_exits_session`** ——
                                   里面还有一道"一记物理按键只消费一次"的闸门
                                   （`esc_swallow`）：收输入框那一记如果再补投一次 0x1B，
                                   这一档直接丢弃，绝不 cancel（P0：用户丢整张截图）。 */
                                esc_replay = !c.esc_exits_session();
                            }
                        }
                        /* 下拉开着时：上下键移高亮、Enter 落选。**必须放在工具字母键之前**，
                           否则 ↑↓ 会先被下面的方向键分支当成"微调选区"吃掉。 */
                        0x26 | 0x28 if c.drop.is_some() => {
                            let n = c.drop_items(c.drop.unwrap()).len() as i32;
                            if n > 0 {
                                let cur = c.drop_hover.unwrap_or(0) as i32;
                                let next = (cur + if w as u32 == 0x28 { 1 } else { -1 })
                                    .clamp(0, n - 1);
                                c.drop_hover = Some(next as usize);
                                c.render();
                            }
                        }
                        0x0D if c.drop.is_some() => {
                            if let Some(i) = c.drop_hover {
                                c.drop_apply(i);
                                c.render();
                            }
                        }
                        /* [ ] 调粗细（Shift 4px），和滚轮同一套边界 */
                        0xDB | 0xDD => {
                            let step = if shift { 4 } else { 1 };
                            let d = if w as u32 == 0xDD { step } else { -step };
                            c.width = (c.width + d).clamp(W_MIN, W_MAX);
                            c.render();
                        }
                        0x46 => {
                            c.fill = !c.fill;
                            c.render();
                        }
                        0x5A if ctrl => {
                            if let Some(op) = c.ops.pop() {
                                c.redo.push(op);
                            }
                            c.render();
                        }
                        0x59 if ctrl => {
                            if let Some(op) = c.redo.pop() {
                                c.ops.push(op);
                            }
                            c.render();
                        }
                        /* Delete：删掉 Select 点中的那张插入图片。
                           只动 `Op::Image` —— 标注的删除仍走橡皮擦，语义不混。 */
                        0x2E => {
                            if let Some(i) = c.sel_op {
                                if matches!(c.ops.get(i), Some(Op::Image(_))) {
                                    c.ops.remove(i);
                                    /* 下标变了，撤销栈里的旧 op 顺序也变了 —— 清掉重做，
                                       免得 Ctrl+Y 把一张已经被删掉的图又塞回来。 */
                                    c.redo.clear();
                                    c.sel_op = None;
                                    c.render();
                                }
                            }
                        }
                        // Ctrl+A：选中整屏（网页版同键）。多框选时**整屏替换**所有块
                        0x41 if ctrl => {
                            c.drop_long();
                            c.sel = Some([0, 0, c.w, c.h]);
                            c.sel0 = [0, 0, c.w, c.h];
                            c.areas = vec![[0, 0, c.w, c.h]];
                            c.render();
                        }
                        /* ⑥ **Tab：多块拼接方向**（owner：「之前的同事截取多个窗口的时候
                           可以用 tab 来控制是纵向拼一张，还是横向拼一张」）。
                           只在**多块**时切换；单块时按了没有意义，所以给一句提示，
                           而不是静默（静默会让用户以为键坏了）。
                           位置放在 `Ctrl+A` 之后、所有交付键之前：它只改状态、不交付。 */
                        0x09 => {
                            if c.areas.len() > 1 {
                                c.stack_dir = c.stack_dir.toggle();
                                c.show_notice(c.stack_dir.label().to_string());
                            } else {
                                c.show_notice("再加一块选区后，Tab 可以切横向 / 纵向拼接".into());
                            }
                        }
                        // Ctrl+Shift+S 另存为（自己选路径），Ctrl+S 存到截图库
                        0x53 if ctrl && shift => deliver_to(c, "saveas"),
                        0x53 if ctrl => deliver_to(c, "save"),
                        0x43 if ctrl => deliver_to(c, "copy"),
                        /* 取色器：C = 复制当前色值（owner 给的界面稿上就写着
                           「按 C 复制颜色值」）。**必须排在 Ctrl+C 之后**，否则会把
                           "复制截图"截胡（0.4.19 的坑）。
                           叉号图章的字母键让给取色（原 C → Z），两条都留在工具栏提示里。 */
                        0x43 if !ctrl => {
                            if let Some(text) = c.color_text() {
                                let _ = am_core::clipimg::set_text(&text);
                            }
                        }
                        /* Ctrl+P：菜单里写着「贴到桌面 Ctrl+P」，但这颗键**从来没人接**
                           （0.4.24 实测：菜单能点、Ctrl+P 按了没反应）。用户报的
                           "快捷键贴图用不了"里有一半就是它。必须放在 `0x50 if !ctrl`
                           （画笔）之前，否则又是一次"裸键截胡 Ctrl 组合"（见下面那条注释）。 */
                        0x50 if ctrl => deliver_to(c, "peek"),
                        /* AM-0003：`Ctrl+B` = 加到灵感板（**最近打开的那块活板**）。
                           单键必须"零选择"，否则等于替用户决定；拿不到活板时
                           **不交付、不结束会话**，只提示一句 —— 用户按错不该把这张截图弄丢。
                           位置：紧挨着上面那颗 `0x50 if ctrl`，因为它同属"交付去向"组。
                           **绝不能**挪到下面 `0x42 if !ctrl`（Blur）那一片去：
                           虽然 `!ctrl` 与 `ctrl` 互斥不会真截胡，但会破坏
                           "所有 `if ctrl` 都在裸键之前"这条可读的既有秩序，
                           下一个人加键时会照着错的位置抄（#46/#79 的教训）。
                           注入闸门不用改：`am_snip_finish` 的 `shortcut_vk` 只映射
                           ctrl+c / ctrl+s / ctrl+shift+s，`Ctrl+B` 不在其中。 */
                        0x42 if ctrl => {
                            match c.targets.latest().cloned() {
                                Some(t) => {
                                    deliver_from(
                                        c,
                                        ACTION_TO_BOARD,
                                        Some(t.key.as_str()),
                                        Some("ctrl+b"),
                                    )
                                }
                                None => c.show_notice(
                                    "没有打开的灵感板：先在主窗右键标签打开一块板".to_string(),
                                ),
                            }
                        }
                        /* 工具字母键（参考稿 §9）。**必须放在所有 `if ctrl` 分支之后**：
                           Rust 的 match 从上往下匹配，裸 `0x43 =>` 写在前面会把
                           Ctrl+C 截胡 —— 0.4.19 就是这个坑（复制、保存、全选全失效）。
                           再加 `if !ctrl` 双保险。 */
                        0x56 if !ctrl => c.pick_tool(Tool::Select),
                        0x52 if !ctrl => c.pick_tool(Tool::Rect),
                        0x45 if !ctrl => c.pick_tool(Tool::Ellipse),
                        0x4C if !ctrl => c.pick_tool(Tool::Line),
                        0x41 if !ctrl => c.pick_tool(Tool::Arrow),
                        0x50 if !ctrl => c.pick_tool(Tool::Pen),
                        0x48 if !ctrl => c.pick_tool(Tool::Marker),
                        0x54 if !ctrl => c.pick_tool(Tool::Text),
                        0x4E if !ctrl => c.pick_tool(Tool::Number),
                        0x4B if !ctrl => c.pick_tool(Tool::Callout),
                        0x4D if !ctrl => c.pick_tool(Tool::Mosaic),
                        0x42 if !ctrl => c.pick_tool(Tool::Blur),
                        0x47 if !ctrl => c.pick_tool(Tool::Block),
                        0x53 if !ctrl => c.pick_tool(Tool::Sticker),
                        0x58 if !ctrl => c.pick_tool(Tool::Check),
                        /* 叉号图章的字母键：C 让给取色器的"复制色值"（owner 2026-11-23），
                           这里换到 Z，工具栏上的键位提示同步改过。 */
                        0x5A if !ctrl => c.pick_tool(Tool::Cross),
                        0x49 if !ctrl => c.pick_tool(Tool::Image),
                        // 方向键：微调选区；Shift+方向键改大小（网页版同手感）
                        0x25 | 0x26 | 0x27 | 0x28 => {
                            if let Some(mut r) = c.sel {
                                let d = 1;
                                match w as u32 {
                                    0x25 => {
                                        if shift {
                                            r[2] -= d
                                        } else {
                                            r[0] -= d
                                        }
                                    }
                                    0x26 => {
                                        if shift {
                                            r[3] -= d
                                        } else {
                                            r[1] -= d
                                        }
                                    }
                                    0x27 => {
                                        if shift {
                                            r[2] += d
                                        } else {
                                            r[0] += d
                                        }
                                    }
                                    _ => {
                                        if shift {
                                            r[3] += d
                                        } else {
                                            r[1] += d
                                        }
                                    }
                                }
                                if r[2] > 4 && r[3] > 4 {
                                    c.sel = Some(r);
                                    c.render();
                                }
                            }
                        }
                        _ => {}
                    }
                    close = c.done.is_some();
                }
            }
            if close {
                PostQuitMessage(0);
            }
            /* 锁已放开：这时候才打"补投被丢弃"的日志（持锁不做 I/O，见 `esc_replay`） */
            if esc_replay {
                crate::log_runtime_opt(
                    "[snip-esc] 丢弃同一记物理按键的第二次 0x1B（不退出会话）",
                );
            }
            /* 工具字母键（V/R/P…）也会换工具，指针同样要补一次 —— 顺序放在
               `PostQuitMessage` 之后、`return` 之前：会话要结束了就没必要再设指针。 */
            if !close {
                refresh_cursor(h);
            }
            0
        }
        WM_PAINT => 0,
        /* ---------- 文字输入框（AM-0007 修 2 ①②） ----------
           EDIT 的底/字**只能**在这里设：`w` 是 EDIT 的 DC，`l` 是 EDIT 句柄。

           **这里绝对不许 `CTX.lock()`**：这条消息会在 `WM_SETFONT` 的同步重绘里
           同步回到本函数，而那一刻 `CTX` 锁还在 `on_mouse` 手上（`start_text`
           从那儿调用）—— std 的 Mutex 不可重入，加锁即死锁。
           所以配色读的是 `start_text` 预先写好的静态量。 */
        WM_CTLCOLOREDIT => {
            use std::sync::atomic::Ordering;
            let dc = w as Hdc;
            /* 正常路径：`EDIT_KEY` 是**色键**，刷满整块再由 `LWA_COLORKEY` 抠成透明 ——
               框内看到的就是底图原像素，字与插入符直接浮在上面。
               兜底路径（色键挂不上）：`start_text` 已把 `EDIT_KEY` 改写成不透明主题底，
               这一处一个字都不用分叉。 */
            SetBkColor(dc, rgb(EDIT_KEY.load(Ordering::SeqCst)));
            SetTextColor(dc, rgb(EDIT_INK.load(Ordering::SeqCst)));
            /* 返回底刷：0 会让 EDIT 退回系统白底（浅色主题下勉强能看，深色下太扎眼）。
               `start_text` 一定先建好刷子，所以正常路径不会走到 0。 */
            EDIT_BRUSH.load(Ordering::SeqCst)
        }
        /* 整个程序被切走（Alt+Tab / 点了别的应用）= 输入框失焦 → 提交。
           **这里只写标记**，处置在消息循环里做（理由见 `APP_ACTIVE` 的注释：
           这条消息可能同步回到持锁的调用点，不能在这里 `CTX.lock()`）。 */
        WM_ACTIVATEAPP => {
            APP_ACTIVE.store(w != 0, std::sync::atomic::Ordering::SeqCst);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(h, msg, w, l),
    }
}

/* ---------------- 入口 ---------------- */

pub struct Delivered {
    pub action: String,
    pub png: Vec<u8>,
    pub place: [f64; 4],
    /// 目标板 key（`tag:x` / `coll:N` / `snap:N`）；只有 `board` 有，其余为 None
    pub target: Option<String>,
    /// 交付入口（`btn` / `menu` / `ctrl+b` / …），**只进日志**。
    /// 为什么要带它：`am_snip_finish` 的审计行一直是 `snip finish action=… from=…`，
    /// 原来 `from` 恒为 `"native"`（整个原生会话共用一个值）。加了 `Ctrl+B` 之后
    /// "用户是点菜单还是按快捷键"这件事必须能从日志里分清，否则出问题只能猜。
    pub from: Option<String>,
}

/// 阻塞运行一次截图会话。返回 None = 用户取消。**必须在有自己的线程里调用**
/// （这里会跑一条 Win32 消息循环）。
///
/// 覆盖层窗口现在还在不在。
///
/// 用途是给主程序那道「上一次截图还没结束」的互斥做**自愈**：那个标志只在会话
/// 线程正常收尾时才会置回 false。万一线程卡在消息循环里、或者窗口被外部销毁
/// （任务管理器结束、DWM 重置、崩溃），标志会永远停在 true，之后每次 F1 都被自己
/// 挡回去 —— 用户看到的就是「F1 坏了，再也截不了图」。窗口都不在了，就不该算
/// "还在截图中"。
pub fn alive() -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(class: *const u16, title: *const u16) -> isize;
    }
    unsafe { FindWindowW(cls().as_ptr(), std::ptr::null()) != 0 }
}

/// 截图会话期间把**本进程的 topmost 浮窗**临时降到 topmost 之下，会话一结束就恢复。
///
/// 为什么需要（owner ①）：覆盖层是 `WS_EX_TOPMOST`，而贴图窗（`main.rs` 里标题
/// 「看图」的 `peek*` 窗）自己也是 `always_on_top(true)`。TOPMOST 是一个 **band**，
/// band 内部的先后由激活顺序决定 —— 用户刚点过贴图窗，它就在覆盖层之上，于是：
/// ① 那块像素是**实时画面**，根本不参与压暗（owner 看到的亮斑）；
/// ② 覆盖层上的选区框 / 工具栏还会被它挡住。
///
/// 把它们降到 `HWND_NOTOPMOST` 之后，任何非 topmost 窗口都不可能压在 topmost 的
/// 覆盖层之上，「覆盖层画的像素 = 用户看到的像素」这条前提才成立。
///
/// 恢复走 `Drop`（Rust 里的 try/finally 等价物）：`run` 里无论正常退出、提前
/// `return None`、还是 panic 展开，都会执行到。**一张都不许漏** —— 漏一张，用户的
/// 贴图会永远沉到别的置顶窗口下面，而他不会知道为什么。
struct TopmostGuard {
    hwnds: Vec<isize>,
}

/// `EnumWindows` 的回调：把**本进程 + 可见 + 当前 topmost** 的顶层窗口收进 `p`。
///
/// 声明成**安全** fn（内部自己包 `unsafe`）是为了和 `main.rs` 那份 `EnumWindows`
/// 的签名逐字一致 —— 同一个符号两种声明会触发 `redeclared with a different
/// signature` 警告，而那种警告最容易在下一次改动里变成真 UB。
extern "system" fn collect_own_topmost(h: isize, p: isize) -> i32 {
    unsafe {
        let out = &mut *(p as *mut Vec<isize>);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        /* 只要本进程的：别人的置顶窗不归我们管，动它是越权 */
        if pid != GetCurrentProcessId() {
            return 1;
        }
        /* 不可见的（贴图热备窗）不用动，也不该动 */
        if IsWindowVisible(h) == 0 {
            return 1;
        }
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOPMOST == 0 {
            return 1;
        }
        out.push(h);
        1
    }
}

impl TopmostGuard {
    /// 降级本进程所有 topmost 顶层窗（`overlay` 自己除外）。
    unsafe fn demote(overlay: Hwnd) -> TopmostGuard {
        let mut found: Vec<isize> = Vec::new();
        EnumWindows(collect_own_topmost, &mut found as *mut Vec<isize> as isize);
        let mut hwnds: Vec<isize> = Vec::new();
        for h in found {
            /* 覆盖层自己必须继续 topmost，否则它会被别人的置顶窗盖住 */
            if h == overlay {
                continue;
            }
            let ok = SetWindowPos(
                h,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            if ok != 0 {
                hwnds.push(h);
            }
        }
        TopmostGuard { hwnds }
    }
}

impl Drop for TopmostGuard {
    fn drop(&mut self) {
        if self.hwnds.is_empty() {
            return;
        }
        unsafe {
            for h in &self.hwnds {
                SetWindowPos(
                    *h,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }
}

/// `theme` 是主窗的 `UI_THEME` 口径（0 未知 / 1 浅 / 2 深）。覆盖层必须跟主窗一个主题 ——
/// 否则深色软件里按 F1 弹出一块白工具栏，看着像别人的软件。
///
/// `targets` = 「加到灵感板」的候选（`snip_begin` 采集一次传进来）。为什么不在这里自己取：
/// 这一层是原生 GDI，拿不到 `AppState`；而候选在一次会话期间不会变。
///
/// `keep`（贴图窗矩形）**0.6.12 起不再参与压暗**（owner ① 改了口径，见 `fill_base`）。
/// 参数与 `Ctx::keep` 都留着：删参数要动 `main.rs`，而这块矩形下一轮若要恢复
/// "只提亮某几块"还省得重做一遍坐标系换算。
pub fn run(
    shot: &screen::Shot,
    theme: u8,
    keep: &[[i32; 4]],
    targets: &SnipTargets,
) -> Option<Delivered> {
    let (w, h) = (shot.w as i32, shot.h as i32);
    if w == 0 || h == 0 {
        return None;
    }
    unsafe {
        let inst = GetModuleHandleW(std::ptr::null());
        let wc = WndClassW {
            style: 0,
            wnd_proc: Some(wnd_proc),
            cls_extra: 0,
            wnd_extra: 0,
            hinstance: inst,
            hicon: 0,
            hcursor: LoadCursorW(0, IDC_CROSS as *const u16),
            hbr_background: 0,
            menu_name: std::ptr::null(),
            class_name: cls().as_ptr(),
        };
        let atom = RegisterClassW(&wc);
        if atom == 0 && CUR.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            // 类已注册过也会返回 0，继续建窗
        }
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            cls().as_ptr(),
            std::ptr::null(),
            WS_POPUP,
            shot.x,
            shot.y,
            w,
            h,
            0,
            0,
            inst,
            std::ptr::null_mut(),
        );
        if hwnd == 0 {
            return None;
        }
        CUR.store(hwnd, std::sync::atomic::Ordering::SeqCst);
        /* ① **贴图窗降到覆盖层之下**（owner ①）。放在这里 = 会话里所有提前 return
           的路径（DIB 建失败、`CreateDIBSection` 失败、消息循环里 cancel）全在
           guard 的作用域内，退出即恢复；见 `TopmostGuard` 的注释。
           ⚠️ 必须是 `_top` 而不是 `_`：`_` 会立刻 drop，等于没降。 */
        let _top = TopmostGuard::demote(hwnd);
        /* 每场会话重新允许打一次滚轮日志（否则只有第一次装包之后的那一场有） */
        WHEEL_LOG_ONCE.store(false, std::sync::atomic::Ordering::SeqCst);

        // DIB
        let mut bi = BitmapInfo::default();
        bi.header.bi_size = std::mem::size_of::<BitmapInfoHeader>() as u32;
        bi.header.bi_width = w;
        bi.header.bi_height = -h;
        bi.header.bi_planes = 1;
        bi.header.bi_bit_count = 32;
        let sdc = GetDC(0);
        let mem = CreateCompatibleDC(sdc);
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(mem, &bi, 0, &mut bits, 0, 0);
        if bmp == 0 || bits.is_null() {
            DestroyWindow(hwnd);
            ReleaseDC(0, sdc);
            return None;
        }
        SelectObject(mem, bmp);
        ReleaseDC(0, sdc);

        // RGBA → BGRA；预压暗
        let n = (w as usize) * (h as usize);
        let mut base = vec![0u8; n * 4];
        for i in 0..n {
            let o = i * 4;
            base[o] = shot.rgba[o + 2];
            base[o + 1] = shot.rgba[o + 1];
            base[o + 2] = shot.rgba[o];
            base[o + 3] = 255;
        }
        let mut dim = base.clone();
        for p in dim.chunks_exact_mut(4) {
            p[0] = ((p[0] as u32 * 45) / 100) as u8;
            p[1] = ((p[1] as u32 * 45) / 100) as u8;
            p[2] = ((p[2] as u32 * 45) / 100) as u8;
        }

        {
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            let mut c = Box::new(Ctx {
                w,
                h,
                ox: shot.x,
                oy: shot.y,
                pal: Palette::from_code(theme),
                mem,
                bits: bits as *mut u8,
                base,
                dim,
                keep: keep.to_vec(),
                sel: None,
                sel0: [0; 4],
                areas: Vec::new(),
                ops: Vec::new(),
                redo: Vec::new(),
                tool: Tool::Select,
                color: DEFAULT_INK,
                width: 3,
                drag: Drag::None,
                anchor: (0, 0),
                cur: (0, 0),
                pts: Vec::new(),
                bar: [0; 4],
                preview: None,
                brush: false,
                number_next: 1,
                hover: None,
                press: None,
                shape: Tool::Rect,
                mosaic_blur: false,
                strength: 6,
                arrow_head: EndStyle::None,
                arrow_tail: EndStyle::Arrow,
                bold: false,
                italic: false,
                font: 0,
                text_sel: TEXT_SEL_DEF,
                drop: None,
                drop_hover: None,
                drop_rect: [0; 4],
                eraser_r: 17,
                /* 荧光笔遮罩：按屏尺寸开一次，之后只清"本笔涂过的那些格子" */
                marker_mask: vec![0u8; (w as usize) * (h as usize)],
                marker_touched: Vec::new(),
                /* 内嵌取色面板：会话开始时收起（点二级条的当前色色块才开） */
                color_open: false,
                color_panel: [0; 4],
                color_drag: None,
                color_hsv: None,
                more_hover: false,
                menu_open: false,
                menu: [0; 4],
                menu_hover: None,
                sub_open: None,
                sub_hover: None,
                sub: [0; 4],
                subbar: [0; 4],
                subbar_hover: None,
                slider_drag: false,
                targets: targets.clone(),
                hint: [0; 4],
                fill: false,
                hwnd,
                keys: [0; 4],
                editor: 0,
                editing: None,
                close_pending: None,
                esc_swallow: false,
                mouse: None,
                hex: false,
                win_hit: None,
                press_win: None,
                moved: false,
                img_req: None,
                sel_op: None,
                img0: [0; 4],
                notice: None,
                /* AM-0006：提示默认走顶部横幅、存活 2600ms；指针从"十字"起步 ——
                   刚按下 F1 时什么都没选，用户下一步就是拖一个框。 */
                notice_at: None,
                notice_ttl: NOTICE_MS,
                cur_kind: CursorKind::Cross,
                wheel_acc: 0,
                /* 「更多」面板：会话开始时收起（第 16 格点了才开） */
                more_open: false,
                more_row: None,
                more: [0; 4],
                /* 多块拼接方向（⑥）：默认纵向 —— 0.6.11 的唯一行为就是纵向，
                   所以"什么都不按"必须还是纵向，用户不会因为升级而换拼法。 */
                stack_dir: StackDir::Vertical,
                /* 长截图（⑤）：默认关。滚轮一次都没滚过时 `long_shot` 是 None，
                   交付路径走原样（不可能出现"半张长图"）。 */
                long_shot: None,
                long_on: false,
                long_rect: [0; 4],
                long_step: None,
                long_hint: [0; 4],
                /* 开局没有洞（洞只在 `long_scroll` 里打，见 `long_hole`） */
                long_hole: None,
                /* 注入闩默认放开；光标位置 `enter_long` 那一刻才记。 */
                long_injecting: false,
                long_echo_n: 0,
                long_log_pending: Vec::new(),
                long_cursor_prev: None,
                long_live: false,
                long_live_prev: None,
                long_miss: 0,
                long_maxh_told: false,
                long_capped: false,
                long_render_at: None,
                done: None,
            });
            /* 第一帧就把放大镜摆在光标旁边：不能等第一次 WM_MOUSEMOVE ——
               用户按下 F1 后手不动的话，屏幕上会什么都没有。 */
            let mut pt = PointI { x: 0, y: 0 };
            if GetCursorPos(&mut pt) != 0 {
                let mx = pt.x - shot.x;
                let my = pt.y - shot.y;
                if mx >= 0 && my >= 0 && mx < w && my < h {
                    c.mouse = Some((mx, my));
                    c.win_hit = c.hover_window(mx, my);
                }
            }
            *g = Some(c);
            if let Some(c) = g.as_mut() {
                c.render();
            }
        }

        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        /* 指针在开窗这一刻就要对：`WM_SETCURSOR` 要等鼠标动一下才来，
           而用户按下 F1 时手是不动的 —— 不补这一下，屏幕上会先看到一个系统箭头。 */
        refresh_cursor(hwnd);

        let mut msg: Msg = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            /* 文本输入框是子控件，Enter/Esc 被它吃掉，所以在这里探一下键状态 */
            {
                let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = g.as_mut() {
                    if c.editor != 0 {
                        /* GetAsyncKeyState 的低位是"自上次调用以来按过"，
                           只判高位（当前按下）会漏掉快速点一下 Enter（30ms 内抬起）。
                           两个位都判，用户怎么按都能提交。 */
                        let enter = GetAsyncKeyState(0x0D);
                        let esc = GetAsyncKeyState(0x1B);
                        if enter < 0 || (enter & 1) != 0 {
                            c.commit_text();
                            c.render();
                        } else if esc < 0 || (esc & 1) != 0 {
                            /* E2E 用例 16：Esc 只收输入框，会话继续 —— 与
                               `WM_KEYDOWN` 的 0x1B 分支共用同一份处置
                               （`esc_closes_editor`，焦点离开 EDIT 的那一路靠它兜住，
                               销毁后焦点还给覆盖层，"再按一次 Esc 退出会话"才成立）。 */
                            c.esc_closes_editor();
                            c.render();
                        } else if !APP_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
                            /* AM-0007 修 2 ④：整个程序被切走 = 输入框失焦 → 提交。
                               放在这里（而不是 `WM_ACTIVATEAPP` 里）才不会和
                               `start_text` 抢 `CTX` 锁，见 `APP_ACTIVE`。 */
                            c.commit_text();
                            c.render();
                        }
                    }
                }
            }
            /* 「等键抬起再收输入框」的收尾 + 「一记 Esc 只消费一次」的闸门复位
               （E2E 用例 16 二轮，P0）。**必须放在这里、且每一条消息都跑一次** ——
               抬起那一记的 `WM_KEYUP` 是投给 EDIT 的，EDIT 不理它，
               全 app 唯一能看到"键松了"的地方就是这条消息循环。 */
            {
                let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = g.as_mut() {
                    let esc_down = esc_key_down();
                    if c.finish_pending_editor_close(esc_down) {
                        c.render();
                    }
                    /* 闸门只在**物理抬起之后**放行：这样同一记按键既不会消费两次，
                       "收掉输入框后再按一次 Esc 退出会话"也照旧成立。 */
                    c.clear_esc_swallow_if_released(esc_down);
                }
            }
            let finished = {
                let g = CTX.lock().unwrap_or_else(|e| e.into_inner());
                g.as_ref().map(|c| c.done.is_some()).unwrap_or(true)
            };
            if finished {
                break;
            }
        }

        let (out, leftover_editor) = {
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            /* 会话结束时还开着的输入框（用户直接按了 Esc / 交付）：**必须显式销毁**。
               它是 `WS_POPUP` 的顶层窗口，理论上会随 owner 一起销毁（Windows 的
               owned-window 规则），但那是"顺便"不是"保证" —— 漏一个就在桌面上
               留一个能打字的空框（AM-0007 修 2 换成弹窗后新增的风险点）。 */
            let leftover = g.as_ref().map(|c| c.editor).unwrap_or(0);
            /* **光标"借出-归还"的唯一收口**（QA 复判 H4 ②）。
               长截图期间光标被搬到选区中心（Chromium 只认 `GetCursorPos`），
               四条出口都汇到这里：交付 / Esc / 右键删块 / panic 兜底 ——
               原先只在 `exit_long` 里还，于是"点完复制"那条路把光标永久留在
               选区中心（`deliver_from` 只写 `c.done`，`exit_long` 根本没被调到）。
               放在 `take()` **之前**：`take()` 之后 `Ctx` 就没人管了。
               顺带解决 `drop_long` 那个"这一场继续跑就还原不了"的退化：
               即使中途被 `drop_long` 清掉，这里也还有一次兜底。 */
            if let Some(c) = g.as_mut() {
                c.long_cursor_restore();
            }
            let mut taken = g.take();
            /* ★ 会话收尾**唯一**的光标归还点：交付（复制/保存/贴图/加板）、取消、
               Esc 全都从这里出去。以前只在 `exit_long` / `drop_long` 里还，
               而 `deliver_from` 走的是"写 done → 会话线程收尾"那条路 ——
               于是用户点完「复制」，覆盖层关掉、鼠标停在选区正中间，得自己挪回去。
               放在这里一处收口，四条出口一起覆盖（`long_cursor_restore` 自身是
               `take()` 语义，重复调用无副作用）。 */
            if let Some(c) = taken.as_mut() {
                c.long_cursor_restore();
            }
            let out = taken.and_then(|mut c| {
                c.done.take().and_then(|d| {
                    if d.action == "cancel" {
                        None
                    } else {
                        Some(Delivered {
                            action: d.action,
                            png: d.png,
                            place: d.place,
                            target: d.target,
                            from: d.from,
                        })
                    }
                })
            });
            (out, leftover)
        };
        if leftover_editor != 0 {
            DestroyWindow(leftover_editor);
            /* ② 会话结束时还开着的输入框：它的插入符位图也在这里回收 */
            free_edit_caret();
        }
        DestroyWindow(hwnd);
        DeleteObject(bmp);
        DeleteDC(mem);
        CUR.store(0, std::sync::atomic::Ordering::SeqCst);
        /* ★ **最后一道保险**：低级鼠标钩子没摘 = 用户交付完截图回到桌面，
           发现整个系统的鼠标按键都点不动。正常路径（`exit_long` / `deliver_to`）
           已经摘过，这里是"任何我没料到的提前 return"的兜底 —— 它幂等、几乎零成本，
           而漏掉的代价是整台机器的鼠标。 */
        long_hook_off();
        out
    }
}

#[cfg(test)]
mod bar_preview {
    /*! 工具栏的离屏渲染预览。

        为什么需要它：工具栏是**像素直绘**，既没有 DOM 也没有热重载，改完配色/圆角/间距
        平时只能"装上看一眼"。这里把工具栏画进一块 DIB 再导出 BMP，几秒钟就能比对，
        避免为了看一像素差异反复打包安装。

        跑法：`cargo test --manifest-path src-tauri/Cargo.toml --release bar_preview -- --ignored`
        产物：`%TEMP%\am-bar-preview.bmp`（左半深色背景、右半浅色 —— 专门验"两边都看得清"）。 */

    use super::*;

    /// 32bpp top-down BMP（只为肉眼检查，不进产品）
    fn write_bmp(path: &std::path::Path, w: i32, h: i32, px: &[u8]) {
        let stride = w as usize * 4;
        let data = stride * h as usize;
        let mut out = Vec::with_capacity(54 + data);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&((54 + data) as u32).to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&(-h).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(data as u32).to_le_bytes());
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&px[..data]);
        std::fs::write(path, out).expect("write bmp");
    }

    /// 造一块离屏 DIB + 一个可画的 `Ctx`（三个测试共用）。
    ///
    /// 以前每个测试各写一份二十来个字段的字面量：`Ctx` 加一个字段就要改三处，漏一处就编不过。
    pub(super) unsafe fn mk_ctx(w: i32, h: i32, pal: Palette) -> (Box<Ctx>, isize) {
        let mut bi = BitmapInfo::default();
        bi.header.bi_size = std::mem::size_of::<BitmapInfoHeader>() as u32;
        bi.header.bi_width = w;
        bi.header.bi_height = -h;
        bi.header.bi_planes = 1;
        bi.header.bi_bit_count = 32;
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(0, &bi, 0, &mut bits, 0, 0);
        let mem = CreateCompatibleDC(0);
        SelectObject(mem, bmp);
        let c = Box::new(Ctx {
            w,
            h,
            ox: 0,
            areas: Vec::new(),
            oy: 0,
            pal,
            mem,
            bits: bits as *mut u8,
            base: vec![0u8; (w * h * 4) as usize],
            dim: vec![0u8; (w * h * 4) as usize],
            keep: Vec::new(),
            sel: None,
            sel0: [0; 4],
            ops: Vec::new(),
            redo: Vec::new(),
            tool: Tool::Arrow,
            color: DEFAULT_INK,
            width: 3,
            drag: Drag::None,
            anchor: (0, 0),
            cur: (0, 0),
            pts: Vec::new(),
            bar: [0; 4],
            preview: None,
            brush: false,
            number_next: 1,
            hover: None,
            press: None,
            shape: Tool::Rect,
            mosaic_blur: false,
            strength: 6,
            arrow_head: EndStyle::None,
            arrow_tail: EndStyle::Arrow,
            bold: false,
            italic: false,
            font: 0,
            text_sel: TEXT_SEL_DEF,
            drop: None,
            drop_hover: None,
            drop_rect: [0; 4],
            eraser_r: 17,
            /* 荧光笔遮罩：与真实会话同一套尺寸（用例里直接画 `Op::Marker`） */
            marker_mask: vec![0u8; (w as usize) * (h as usize)],
            marker_touched: Vec::new(),
            /* 内嵌取色面板：离屏测试默认收起（与真实会话一致，用例自己开） */
            color_open: false,
            color_panel: [0; 4],
            color_drag: None,
            color_hsv: None,
            more_hover: false,
            menu_open: false,
            menu: [0; 4],
            menu_hover: None,
            sub_open: None,
            sub_hover: None,
            sub: [0; 4],
            subbar: [0; 4],
            subbar_hover: None,
            slider_drag: false,
            fill: false,
            hwnd: 0,
            keys: [0; 4],
            editor: 0,
            editing: None,
            close_pending: None,
            esc_swallow: false,
            /* 取色器 / 窗口识别（0.5.x）：离屏测试没有光标，默认不显示放大镜。 */
            mouse: None,
            hex: false,
            win_hit: None,
            press_win: None,
            moved: false,
            /* 插入图片（0.6.5）：离屏测试不弹对话框，默认没有请求/选中/提示。 */
            img_req: None,
            sel_op: None,
            img0: [0; 4],
            notice: None,
            /* AM-0006：离屏测试不弹浮动提示，指针从十字起步（与真实会话的初值一致）。 */
            notice_at: None,
            notice_ttl: NOTICE_MS,
            cur_kind: CursorKind::Cross,
            wheel_acc: 0,
            /* 「更多」面板：默认收起（与真实会话一致，单测自己开） */
            more_open: false,
            more_row: None,
            more: [0; 4],
            /* ⑥⑦（owner ⑤⑥）：离屏测试默认"纵向拼接 + 没有长截图"，与真实会话一致。 */
            stack_dir: StackDir::Vertical,
            long_shot: None,
            long_on: false,
            long_rect: [0; 4],
            long_step: None,
            long_hint: [0; 4],
            /* 离屏测试默认"没有洞"（要测打洞的用例自己 `long_hole_open`） */
            long_hole: None,
            /* 长截图注入滚轮的两个新字段：默认"没在注入"、"没记过光标" */
            long_injecting: false,
            long_echo_n: 0,
            long_log_pending: Vec::new(),
            long_cursor_prev: None,
            /* 手动滚动（B 方案）：默认没开、没上一拍、没拼过 */
            long_live: false,
            long_live_prev: None,
            long_miss: 0,
            long_maxh_told: false,
            long_capped: false,
            long_render_at: None,
            done: None,
            /* AM-0003 的二级面板：默认收起、无候选（几何单测自己造 targets）。 */
            targets: SnipTargets::default(),
            hint: [0; 4],
        });
        (c, bmp)
    }

    /// 按语义查主条下标（**预览专用**）。
    ///
    /// 为什么不再写死数字：`BAR` 从 17 项缩到 15 项后下标整体左移，
    /// 写死的 `Some(13)` / `bar_item_x(15)` 会**静默地预览了另一格** —— 不报错、只误导。
    /// 这不是改判据（这几处本来就只是"我要预览某一块"的定位），改成查表让它永不失效。
    fn bar_index(pred: impl Fn(BarKind) -> bool) -> usize {
        (0..BAR.len())
            .find(|i| pred(BAR[*i]))
            .expect("预览要预览的那一格不在 BAR 里")
    }

    /// 主条总宽 —— **与产品自己的 `bar_layout` 同一个口径**：左内距 20 + 所有项宽 + 所有间隙。
    ///
    /// AM-0004 修正：以前这里写的是 `10 + Σw + tail_w`（**不含任何间隙**），
    /// 于是预览里的卡片比实际窄 76px ——「取消」那一格被画到卡片**外面**，
    /// 而 T02 判据"条宽实测 = 615"也因此永远判不出。
    /// 这不是改判据，是把测试脚手架的口径对齐 `bar_layout`（产品那边一行没动）。 */
    fn bar_total_w() -> i32 {
        let mut bw = 0;
        let mut prev: Option<BarKind> = None;
        for k in BAR.iter().copied() {
            if let Some(p) = prev {
                bw += bar_gap(p, k);
            }
            bw += bar_w(k);
            prev = Some(k);
        }
        bw
    }

    /// 背景左半深、右半浅 —— 面板要在这两类截图上都看得清，这是预览的主要目的
    unsafe fn paint_bg(c: &Ctx, w: i32, h: i32) {
        let px = std::slice::from_raw_parts_mut(c.bits, (w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                let (r, g, b) = if x < w / 2 {
                    (0x2A, 0x2A, 0x2E)
                } else {
                    (0xF0, 0xF0, 0xEC)
                };
                px[o] = b;
                px[o + 1] = g;
                px[o + 2] = r;
                px[o + 3] = 0xFF;
            }
        }
    }

    /// 把整块画布铺成一种实色**并把 alpha 写满 255**。
    ///
    /// 为什么不直接用 `pfill`：`put()` 只写 RGB 三个字节（设计 §1.C），
    /// 而新建的 DIB 第 4 字节是 0 —— BMP 会带着 alpha=0 存下来，看图器里就是一片黑。
    /// `paint_bg` 之所以没问题，正是因为它手写了 `px[o+3] = 0xFF`。
    unsafe fn fill_solid(c: &Ctx, w: i32, h: i32, color: u32) {
        let (r, g, b) = (
            ((color >> 16) & 0xFF) as u8,
            ((color >> 8) & 0xFF) as u8,
            (color & 0xFF) as u8,
        );
        let px = std::slice::from_raw_parts_mut(c.bits, (w * h * 4) as usize);
        for p in px.chunks_exact_mut(4) {
            p[0] = b;
            p[1] = g;
            p[2] = r;
            p[3] = 0xFF;
        }
    }

    /// 把一块区域按整数倍放大后另存（1px 的边、6px 的三角在 1:1 下看不清）
    unsafe fn write_zoom(
        c: &Ctx,
        name: &str,
        x0: i32,
        y0: i32,
        zw: i32,
        zh: i32,
        s: i32,
        w: i32,
        h: i32,
    ) {
        let px = std::slice::from_raw_parts(c.bits, (w * h * 4) as usize);
        let mut tile = vec![0u8; (zw * s * zh * s * 4) as usize];
        for y in 0..zh * s {
            for x in 0..zw * s {
                let sx = (x0 + x / s).clamp(0, w - 1);
                let sy = (y0 + y / s).clamp(0, h - 1);
                let so = ((sy * w + sx) * 4) as usize;
                let dof = ((y * zw * s + x) * 4) as usize;
                tile[dof..dof + 4].copy_from_slice(&px[so..so + 4]);
            }
        }
        write_bmp(&std::env::temp_dir().join(name), zw * s, zh * s, &tile);
    }

    /// 贴图窗矩形（0.6.11 用来"压暗之后提亮"）。
    ///
    /// **0.6.12（owner ①）起这里断言的是反过来的事实**：贴图窗要和桌面其它内容
    /// 一起变灰。旧断言编码的正是 owner 这次要改掉的那个行为，所以它是被**反转**，
    /// 不是被删掉 —— 留着它，下一次谁想再"提亮某块矩形"，会先看到这条测试。
    ///
    /// 钉住两件事：矩形内 = `dim`（压暗后的像素）；矩形外同样 = `dim`。
    #[test]
    fn peek_rects_are_dimmed_like_the_desktop() {
        unsafe {
            let (mut c, _bmp) = mk_ctx(200, 120, Palette::dark());
            for p in c.base.chunks_exact_mut(4) {
                p[0] = 200;
                p[1] = 200;
                p[2] = 200;
                p[3] = 255;
            }
            for p in c.dim.chunks_exact_mut(4) {
                p[0] = 40;
                p[1] = 40;
                p[2] = 40;
                p[3] = 255;
            }
            c.keep = vec![[50, 20, 40, 40]];
            c.sel = None;
            c.fill_base();
            let at = |x: i32, y: i32| -> u8 {
                let o = ((y as usize) * (c.w as usize) + x as usize) * 4;
                *c.bits.add(o)
            };
            assert_eq!(at(60, 30), 40, "贴图矩形里也必须压暗（owner ①：不再留亮斑）");
            assert_eq!(at(10, 10), 40, "矩形外照常压暗");
            assert_eq!(at(95, 30), 40, "矩形右边界外照常压暗");
        }
    }

    /// 离屏预览：两套主题各出一组对照图（**AM-0004 起文件名一律带 `-v2`**）。
    ///
    /// 验收标准来自设计稿 v2.1：深浅各有对照图；斜置图钉在 22px 下要清楚；
    /// 面板压在浅色/深色两种背景上都不能融掉。
    ///
    /// **旧基线（无 `-v2` 的那 8 张）已作废**，本测试开头会把它们从 `%TEMP%` 删掉：
    /// 图标换了 path、换了线宽档、换了光栅算法，"旧图 vs 新图"不存在逐像素可比性，
    /// 留着只会让下一个人拿它当基准（设计 §9.7 明令禁止）。
    #[test]
    #[ignore = "导出工具栏预览图，人工看效果"]
    fn bar_preview() {
        /* 先清旧基线：8 张无后缀的图 = 图标重画之前的口径，任何对比都会产生伪差异。 */
        for stale in [
            "am-bar-dark.bmp",
            "am-bar-light.bmp",
            "am-swatch-dark.bmp",
            "am-swatch-light.bmp",
            "am-zoom-copy-dark.bmp",
            "am-zoom-copy-light.bmp",
            "am-zoom-color-dark.bmp",
            "am-zoom-color-light.bmp",
        ] {
            let _ = std::fs::remove_file(std::env::temp_dir().join(stale));
        }
        unsafe {
            let (w, h) = (1500i32, 620i32);
            for (tag, pal) in [("dark", Palette::dark()), ("light", Palette::light())] {
                let (mut c, bmp) = mk_ctx(w, h, pal);
                paint_bg(&c, w, h);

                /* 第一张：主条（**15 格平铺**）+ 选中 / 悬停 / 复制格 ▾ 三态 */
                c.sel = Some([0, 0, 40, 40]); // 只为了让 has_sel() 成立（预览不画选区框）
                let bw = bar_total_w();
                c.bar = [(w - bw) / 2, 250, bw, BAR_H];
                c.tool = Tool::Pen;
                /* 悬停落在**取消**那一格上（最右第二个，放大后能看清 danger 悬停底） */
                c.hover = Some(bar_index(|k| matches!(k, BarKind::Act("cancel"))));
                /* 复制格的 ▾ 只在悬停时出现，这里强制打开以便核对 */
                c.more_hover = true;
                c.draw_bar();
                c.draw_bar_tip();

                /* 命中几何对账表：x 相对 `bar[0]`、宽、以及条总宽。
                   只打印一次（dark 那轮），QA 拿它逐格比对实拍（`.workbuddy/s-bar.png`：
                   13 个格子步长 40、两个分隔槽 5、总宽 530）。 */
                if tag == "dark" {
                    let mut line = String::from("bar_item_x:");
                    for i in 0..c.bar_len() {
                        line.push_str(&format!(" {}={}", i, c.bar_item_x(i) - c.bar[0]));
                    }
                    println!("{line}");
                    let mut wline = String::from("bar_item_w:");
                    for i in 0..c.bar_len() {
                        wline.push_str(&format!(" {}={}", i, bar_w(c.bar_item(i))));
                    }
                    println!("{wline}");
                    let seps = BAR.iter().filter(|k| matches!(k, BarKind::Sep)).count();
                    println!("bar_seps: {seps}  bar_total_w: {bw}");
                }

                let out = std::env::temp_dir().join(format!("am-bar-{tag}-v3.bmp"));
                let px = std::slice::from_raw_parts(c.bits, (w * h * 4) as usize);
                write_bmp(&out, w, h, px);
                println!("preview: {}", out.display());

                /* 放大复制格（一格两用：左段复制 / 右段 ▾） */
                let (zy, zh) = (c.bar[1] - 6, BAR_H + 12);
                write_zoom(
                    &c,
                    &format!("am-zoom-copy-{tag}-v3.bmp"),
                    c.bar_item_x(bar_index(|k| matches!(k, BarKind::Act("copy")))) - 6,
                    zy,
                    BTN_W + 12,
                    zh,
                    8,
                    w,
                    h,
                );

                /* 第二张起：**每种工具的二级条各出一张**（逐格核对实拍 `r2c-*.png`）。
                   二级条的宽度随内容变，所以每张图都重新 `subbar_layout` —— 正好把
                   "布局与内容同源"这件事也一起验了。 */
                for t in [
                    Tool::Rect,
                    Tool::Arrow,
                    Tool::Pen,
                    Tool::Marker,
                    Tool::Mosaic,
                    Tool::Text,
                    Tool::Eraser,
                ] {
                    paint_bg(&c, w, h);
                    c.tool = t;
                    c.sel = Some([0, 0, 40, 40]);
                    c.hover = None;
                    c.more_hover = false;
                    /* 直接摆位：`bar_layout` 会按选区重算 y，预览要的是固定摆位 */
                    c.bar = [(w - bw) / 2, 250, bw, BAR_H];
                    c.subbar_layout();
                    c.draw_bar();
                    c.draw_subbar();
                    if tag == "dark" {
                        println!(
                            "subbar {:?}: x={} w={} h={}",
                            t, c.subbar[0] - c.bar[0], c.subbar[2], c.subbar[3]
                        );
                    }
                    let outs =
                        std::env::temp_dir().join(format!("am-subbar-{t:?}-{tag}-v3.bmp"));
                    let pxs = std::slice::from_raw_parts(c.bits, (w * h * 4) as usize);
                    write_bmp(&outs, w, h, pxs);
                    println!("preview: {}", outs.display());
                }
                /* 下拉展开态：字体 / 字号（这一轮新增的两个**真**下拉）。
                   单独出图是因为它们是新浮层：要核"贴不贴那一格、悬停项亮不亮、
                   当前项有没有标记"。 */
                for (k, name) in [(DropKind::Font, "font"), (DropKind::Size, "size")] {
                    paint_bg(&c, w, h);
                    c.tool = Tool::Text;
                    c.sel = Some([0, 0, 40, 40]);
                    c.bar = [(w - bw) / 2, 250, bw, BAR_H];
                    c.subbar_layout();
                    c.drop = Some(k);
                    c.drop_hover = Some(1);
                    c.drop_layout();
                    c.draw_bar();
                    c.draw_subbar();
                    c.draw_drop();
                    let outd = std::env::temp_dir().join(format!("am-drop-{name}-{tag}-v3.bmp"));
                    let pxd = std::slice::from_raw_parts(c.bits, (w * h * 4) as usize);
                    write_bmp(&outd, w, h, pxd);
                    println!("preview: {}", outd.display());
                }
                c.drop = None;
                c.drop_hover = None;

                /* 恢复一个"能画二级条"的状态给后面几组用 */
                c.tool = Tool::Pen;
                c.render();
                paint_bg(&c, w, h);

                /* ---- 第三组：图标专项（AM-0004 新增，设计 §9.7） ----
                   `am-icons-{tag}-v2`：31 个图标 × 20 / 15 / 12px 各一行
                     → 核 R2（一样大：没有哪个明显小一圈）+ R3（一样粗：没有第二种线宽）；
                   `am-icon-corner-{undo,marker}-8x-v2`：8× 折点特写
                     → 核 R4（折点与直段同色、没有"疙瘩"）。
                   底色用 `pal.bg`（图标真实的背景），不铺 preview 的深浅分半底。 */
                let (iw, ih) = (1120i32, 470i32);
                let (mut ci, bmpi) = mk_ctx(iw, ih, pal);
                fill_solid(&ci, iw, ih, pal.bg);
                for (row, size) in [(60i32, 20.0f32), (150, 15.0), (230, 12.0)] {
                    for (i, (name, _)) in ICONS.iter().enumerate() {
                        let cx = 30 + i as i32 * 34 + 10;
                        ci.draw_icon(cx as f32, row as f32 + size * 0.5, size, name, pal.icon);
                    }
                }
                /* 折点特写用两颗：`undo`（弧线转角）与 `marker`（笔尖的尖角 + 弧） */
                ci.draw_icon(60.0, 380.0, 20.0, "undo", pal.icon);
                ci.draw_icon(180.0, 380.0, 20.0, "marker", pal.icon);
                let outi = std::env::temp_dir().join(format!("am-icons-{tag}-v2.bmp"));
                let pxi = std::slice::from_raw_parts(ci.bits, (iw * ih * 4) as usize);
                write_bmp(&outi, iw, ih, pxi);
                write_zoom(
                    &ci,
                    &format!("am-icon-corner-undo-8x-{tag}-v2.bmp"),
                    50,
                    370,
                    20,
                    20,
                    8,
                    iw,
                    ih,
                );
                write_zoom(
                    &ci,
                    &format!("am-icon-corner-marker-8x-{tag}-v2.bmp"),
                    170,
                    370,
                    20,
                    20,
                    8,
                    iw,
                    ih,
                );
                println!("preview: {}", outi.display());
                DeleteDC(ci.mem);
                DeleteObject(bmpi);

                /* ---- 第四组：图标四态并排（T02 的按下态落地后才能真正出图） ----
                   同一颗图标（rect）的 常态 / 悬停 / 选中 / 按下 —— 四态必须**肉眼可分**，
                   否则用户按下去没有反馈（AC-07 ②）。格宽用真实 `BTN_W`，不放大：
                   放大后会骗人（真机上按钮就这么大）。 */
                let (tw, th2) = (4 * 60 + 20, 96);
                let (mut ct, bmpt) = mk_ctx(tw, th2, pal);
                fill_solid(&ct, tw, th2, pal.bg);
                let states = [
                    (false, false, false, pal.icon),
                    (false, true, false, pal.icon),
                    (true, false, false, pal.accent),
                    (false, false, true, pal.icon),
                ];
                for (k, (active, hover, press, ink)) in states.iter().enumerate() {
                    let ix = 20 + k as i32 * 60;
                    ct.bar_btn(ix, 24, BTN_W, BAR_H, *active, *hover, *press);
                    /* 按下时图标下移 1px（与 `draw_bar` 同一套） */
                    ct.draw_icon(
                        (ix + BTN_W / 2) as f32,
                        (24 + BAR_H / 2 + i32::from(*press)) as f32,
                        20.0,
                        "rect",
                        *ink,
                    );
                }
                let outt = std::env::temp_dir().join(format!("am-icon-states-{tag}-v2.bmp"));
                let pxt = std::slice::from_raw_parts(ct.bits, (tw * th2 * 4) as usize);
                write_bmp(&outt, tw, th2, pxt);
                println!("preview: {}", outt.display());
                DeleteDC(ct.mem);
                DeleteObject(bmpt);

                /* ---- 第五组：菜单 4 行 + 分隔线 + 尾部 + 二级面板 ----
                   这是 T03 的主交付物：6 个位置（4 动作 + 1 分隔 + 1 二级），
                   `Ctrl+Shift+S` 键帽必须**完整不被裁**、与文案至少 8px 间隙。 */
                let (mw, mh2) = (900i32, 560i32);
                let (mut cm, bmpm) = mk_ctx(mw, mh2, pal);
                paint_bg(&cm, mw, mh2);
                cm.sel = Some([40, 40, 300, 200]);
                cm.bar_layout();
                cm.menu_open = true;
                cm.targets = SnipTargets {
                    boards: vec![
                        SnipTarget {
                            key: "tag:参考".into(),
                            label: "参考".into(),
                        },
                        SnipTarget {
                            key: "coll:3".into(),
                            label: "分组 #3".into(),
                        },
                    ],
                };
                cm.menu_hover = Some(1);
                cm.menu_layout();
                cm.draw_bar();
                cm.draw_menu();
                cm.sub_open = Some(MENU_ITEMS.len() + 1);
                cm.sub_layout();
                cm.sub_hover = Some(0);
                cm.draw_sub();
                let outm = std::env::temp_dir().join(format!("am-menu-{tag}-v2.bmp"));
                let pxm = std::slice::from_raw_parts(cm.bits, (mw * mh2 * 4) as usize);
                write_bmp(&outm, mw, mh2, pxm);
                println!("preview: {}", outm.display());
                /* 菜单放大 3×（键帽与文案的 8px 间隙、分隔线内缩 12 都在这一张里量） */
                write_zoom(&cm, &format!("am-menu-zoom-{tag}-v2.bmp"), cm.menu[0] - 6, cm.menu[1] - 6, 250, 195, 3, mw, mh2);
                DeleteDC(cm.mem);
                DeleteObject(bmpm);

                /* ---- 第六组：画布元素（尺寸标签 / 放大镜 / 未选区提示） ----
                   底用中性灰 `0x808080`：深浅两套卡片压在同一个底上，谁糊了一眼看得出。 */
                let (gw, gh) = (900i32, 560i32);
                let (mut cg, bmpg) = mk_ctx(gw, gh, pal);
                fill_solid(&cg, gw, gh, 0x808080);
                /* 尺寸标签：主行尺寸 + 次行坐标（浅色主题下**不再是黑块白字**） */
                cg.sel = Some([60, 250, 360, 200]);
                cg.draw_sel();
                /* 放大镜：右下角，含一行提示（LOUPE_HINT_H 36 → 20） */
                cg.mouse = Some((700, 320));
                cg.draw_loupe();
                /* 未选区提示：顶部居中（只在 sel=None 时出现） */
                cg.sel = None;
                cg.hint_layout();
                cg.draw_hint();
                let outg = std::env::temp_dir().join(format!("am-canvas-{tag}-v2.bmp"));
                let pxg = std::slice::from_raw_parts(cg.bits, (gw * gh * 4) as usize);
                write_bmp(&outg, gw, gh, pxg);
                println!("preview: {}", outg.display());
                DeleteDC(cg.mem);
                DeleteObject(bmpg);

                DeleteDC(c.mem);
                DeleteObject(bmp);
            }
        }
    }

    /// 二级选项条的命中回归：绘制与命中共用 `subbar_items()` 一份排布，
    /// 每一格的中心都必须命回自己（差 1px 就是"点上去没反应"）。
    ///
    /// 这一条替代了旧版的 `tray_and_palette_hit_each_item`（托盘 + 弹出调色板都删了）。
    /// **判据没降低**：旧版钉的是"托盘每一项 + 色板每一格"，这里钉"每种工具的每一格 +
    /// 色板每一格 + 没选区时一律不响应"。
    #[test]
    fn sub_bar_hit_each_item() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1400, 700, Palette::dark());
            c.sel = Some([40, 40, 500, 300]);
            c.bar = [200, 300, bar_total_w(), BAR_H];

            /* ① 每种有二级条的工具：逐格中心命中自己 */
            for t in [
                Tool::Rect,
                Tool::Ellipse,
                Tool::Arrow,
                Tool::Pen,
                Tool::Marker,
                Tool::Mosaic,
                Tool::Blur,
                Tool::Text,
                Tool::Eraser,
            ] {
                c.tool = t;
                c.subbar_layout();
                assert!(c.subbar[2] > 0, "{t:?} 的二级条没算出来");
                let (items, total) = c.subbar_items();
                assert!(total > 0, "{t:?} 的二级条宽度是 0");
                assert_eq!(items.len(), c.kinds_of(t).len(), "{t:?} 排布与种类数不一致");
                for (n, (k, r)) in items.iter().enumerate() {
                    let x = c.subbar[0] + r[0] + r[2] / 2;
                    let y = c.subbar[1] + r[1] + r[3] / 2;
                    assert_eq!(
                        c.subbar_hit(x, y),
                        Some(*k),
                        "{t:?} 第 {n} 格（{k:?}）没命中自己"
                    );
                }
                /* 条内最右一格的右边界外 1px 不该命中（宽度没算错） */
                assert_eq!(
                    c.subbar_hit(c.subbar[0] + total, c.subbar[1] + SUB_H / 2),
                    None
                );
            }

            /* ② 色板 20 格逐个命中（形状工具的色板） */
            c.tool = Tool::Pen;
            c.subbar_layout();
            let pal = c.sub_rect(SubKind::Palette).expect("铅笔二级条必须有色板");
            let oy = (SUB_H - PAL_H) / 2;
            for (i, want) in PALETTE.iter().enumerate() {
                let col = i as i32 % PAL_COLS;
                let row = i as i32 / PAL_COLS;
                let x = pal[0] + col * (PAL_CELL + PAL_GAP) + PAL_CELL / 2;
                let y = pal[1] + oy + row * (PAL_CELL + PAL_GAP) + PAL_CELL / 2;
                assert_eq!(c.palette_at(pal, x, y), Some(*want), "第 {i} 个色块没命中");
            }
            /* 格与格之间的 2px 缝不算命中 */
            let gapx = pal[0] + PAL_CELL + PAL_GAP / 2;
            assert_eq!(c.palette_at(pal, gapx, pal[1] + oy + PAL_CELL / 2), None);

            /* ③ 没选区：二级条与主条都不响应（它们根本不画） */
            c.sel = None;
            c.subbar_layout();
            assert_eq!(
                c.subbar_hit(c.subbar[0] + 4, c.subbar[1] + SUB_H / 2),
                None,
                "没选区还能点中二级条 = 会点到看不见的控件"
            );
            assert_eq!(c.bar_hit(c.bar[0] + 8, c.bar[1] + 4), None);

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 二级条总宽必须贴着实拍（误差 ≤ 8px）。
    ///
    /// 期望值是**从实拍图上量出来的**（`.workbuddy/m0.png` / `r2c-*.png`，
    /// 125% DPI 物理像素）：形状 369、箭头 343、铅笔 244、荧光笔 284、
    /// 马赛克 246、文字 584、橡皮 80。
    /// 为什么给 8px 容差而不是逐像素：格与格之间的缝隙是取整的，逐格累计必然差几个像素；
    /// 8px 是"肉眼在 40px 高的条上分不出"的量级，再大就会明显宽/窄一截。
    #[test]
    fn sub_bar_widths_track_the_reference() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1400, 700, Palette::dark());
            c.sel = Some([40, 40, 500, 300]);
            c.bar = [200, 260, bar_total_w(), BAR_H];
            for (t, want) in [
                (Tool::Rect, 369),
                (Tool::Arrow, 343),
                (Tool::Pen, 244),
                (Tool::Marker, 284),
                (Tool::Mosaic, 246),
                (Tool::Text, 584),
                (Tool::Eraser, 80),
            ] {
                c.tool = t;
                c.subbar_layout();
                let got = c.subbar[2];
                assert!(
                    (got - want).abs() <= 8,
                    "{t:?} 二级条宽 {got}，实拍 {want}（差 {}）",
                    got - want
                );
                assert_eq!(c.subbar[3], SUB_H, "{t:?} 二级条高度必须与主条一致");
            }
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 字体 / 字号两个下拉：几何、命中、翻屏、回写。
    #[test]
    fn font_and_size_dropdowns_hit_each_item() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1400, 800, Palette::dark());
            c.sel = Some([40, 40, 500, 300]);
            c.bar = [200, 200, bar_total_w(), BAR_H];
            c.tool = Tool::Text;
            c.subbar_layout();
            for (k, n) in [
                (DropKind::Font, FONTS.len()),
                (DropKind::Size, TEXT_SIZES.len()),
            ] {
                c.drop = Some(k);
                c.drop_hover = None;
                c.drop_layout();
                assert!(c.drop_rect[2] > 0, "{k:?} 下拉没算出来");
                assert_eq!(c.drop_items(k).len(), n, "{k:?} 候选数不对");
                for i in 0..n {
                    let x = c.drop_rect[0] + 6;
                    let y = c.drop_rect[1] + DROP_PAD + i as i32 * DROP_ITEM_H + DROP_ITEM_H / 2;
                    assert_eq!(c.drop_hit(x, y), Some(i), "{k:?} 第 {i} 项没命中");
                }
                /* 上内距不该命中任何项 */
                assert_eq!(c.drop_hit(c.drop_rect[0] + 6, c.drop_rect[1] + 2), None);
                /* 选第 1 项 → 收起并回写 */
                c.drop_apply(1);
                assert_eq!(c.drop, None, "选完必须收起");
                match k {
                    DropKind::Font => assert_eq!(c.font, 1, "字体下标没回写"),
                    DropKind::Size => assert_eq!(c.text_sel, 1, "字号档位没回写"),
                }
            }
            /* 贴着屏幕底：放不下必须翻到锚点上方 */
            c.bar = [200, 720, bar_total_w(), BAR_H];
            c.subbar_layout();
            c.drop = Some(DropKind::Font);
            c.drop_layout();
            assert!(
                c.drop_rect[1] + c.drop_rect[3] <= c.subbar[1],
                "下方放不下时下拉必须翻到上方"
            );
            assert!(c.drop_rect[1] >= 4, "翻上去也不能出屏");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 橡皮擦必须是"还原冻结帧"，不是"删 op"。
    ///
    /// 三条判据：① 半径内恢复成 base 原样；② 半径外仍是标注色；
    /// ③ **选区块外**不许被擦亮（那里是压暗层，还原 base 会擦出一个亮洞）。
    #[test]
    fn eraser_restores_frozen_frame_only_inside_selection() {
        unsafe {
            let (mut c, bmp) = mk_ctx(200, 120, Palette::dark());
            for p in c.base.chunks_exact_mut(4) {
                p[0] = 200;
                p[1] = 100;
                p[2] = 50;
                p[3] = 255;
            }
            for p in c.dim.chunks_exact_mut(4) {
                p[0] = 80;
                p[1] = 40;
                p[2] = 20;
                p[3] = 255;
            }
            c.sel = Some([20, 20, 120, 80]);
            c.areas = vec![[20, 20, 120, 80]];
            c.fill_base();
            /* 取 BGRA 三元组（与 erase 的写入顺序一致） */
            let at = |c: &Ctx, x: i32, y: i32| -> (u8, u8, u8) {
                let o = ((y as usize) * (c.w as usize) + x as usize) * 4;
                (*c.bits.add(o), *c.bits.add(o + 1), *c.bits.add(o + 2))
            };
            let base_px = at(&c, 50, 50);
            assert_eq!(base_px, (200, 100, 50), "选区内应当是原始冻结帧");
            /* 盖一块不透明标注上去 */
            c.draw_op(&Op::Block([40, 40, 40, 20], 0xFF0000));
            assert_eq!(at(&c, 50, 50), (0, 0, 255), "标注没画上去");
            /* 只擦中间一小块 */
            c.draw_op(&Op::Erase(vec![(60, 50)], 10));
            assert_eq!(at(&c, 60, 50), (200, 100, 50), "半径内必须还原成冻结帧");
            assert_eq!(at(&c, 60, 47), (200, 100, 50), "笔迹附近也要还原（不是只有圆心）");
            assert_eq!(at(&c, 41, 41), (0, 0, 255), "半径外不该被擦到");
            /* 橡皮点挪到选区块外：压暗层不许被擦亮 */
            c.draw_op(&Op::Erase(vec![(6, 6)], 6));
            assert_eq!(at(&c, 6, 6), (80, 40, 20), "块外必须保持压暗（不能擦出亮洞）");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 12 个工具的"都能画"回归测试（owner 2026-11-18 要求逐个试一遍）。
    ///
    /// 真机 GUI 自动化在多屏虚拟桌面下坐标换算不可靠（截图 2560×1600，鼠标主屏 1600×1025），
    /// 所以这里直接走产品自己的 `make_op` + `draw_op`：每个工具都产出真实像素而不是空操作，
    /// 箭头方向、马赛克两种形态、序号自动递增也一并钉住。
    #[test]
    fn every_tool_draws_pixels() {
        unsafe {
            let (w, h) = (420i32, 320i32);
            let (mut c, bmp) = mk_ctx(w, h, Palette::dark());
            c.tool = Tool::Select;
            c.color = 0xFF2244;

            let a = (40i32, 40i32);
            let b = (180i32, 140i32);
            let pts = vec![(50, 160), (90, 190), (140, 170), (190, 210)];
            /* 每个 Tool 经 make_op 生成 Op，再经真实 draw_op 画进 DIB。
               文字不走 make_op —— 它点击后弹 EDIT 输入框，由 `start_text` 生成 Op::Text，
               所以下面单独用 Op::Text 验证绘制。 */
            for tool in [
                Tool::Rect,
                Tool::Ellipse,
                Tool::Line,
                Tool::Arrow,
                Tool::Pen,
                Tool::Marker,
                /* 橡皮擦（这一版走 `Op::Erase`：按像素还原，不再删 op） */
                Tool::Eraser,
            ] {
                c.tool = tool;
                let op = c.make_op(a, b, &pts).unwrap_or_else(|| panic!("{tool:?} 没产出 Op"));
                eprintln!("drawing {tool:?}");
                c.draw_op(&op);
            }
            /* 马赛克 / 高斯模糊都是两种形态：矩形 + 画笔（owner 2026-11-19 要的） */
            for tool in [Tool::Mosaic, Tool::Blur] {
                c.tool = tool;
                c.brush = false;
                let op = c.make_op(a, b, &pts).unwrap_or_else(|| panic!("{tool:?} 矩形没产出 Op"));
                c.draw_op(&op);
                c.brush = true;
                let op = c.make_op(a, b, &pts).unwrap_or_else(|| panic!("{tool:?} 画笔没产出 Op"));
                assert!(
                    matches!(op, Op::MosaicPath(..) | Op::BlurPath(..)),
                    "{tool:?} 画笔形态生成的不是路径 Op"
                );
                c.draw_op(&op);
            }
            c.brush = false;
            /* 序号。文字不在这里画：DrawTextW 依赖真实窗口 DC + EDIT 输入流程，
               在这个裸内存 DC 上会崩（离屏预览只验工具栏图标，不验文字）。 */
            c.draw_op(&Op::Number(240, 80, 1, 0xFF2244));
            /* 文字带样式（粗体 / 斜体 / 字号 / 字体族）：bbox 必须跟着字号走，
               而且样式**存在 op 里**（撤销重做搬 op 时不会丢） */
            let st = TextStyle {
                size: 16,
                bold: true,
                italic: true,
                family: FONTS[1],
            };
            let tb = Op::Text("测试".into(), 240, 180, 0xFFFFFF, st).bbox();
            assert!(tb[2] > 0, "文字包围盒宽度必须是正的");
            assert_eq!(tb[3], 16 + 8, "包围盒高度要跟着字号");
            match Op::Text("x".into(), 0, 0, 0, st) {
                Op::Text(_, _, _, _, got) => {
                    assert!(got.bold && got.italic);
                    assert_eq!(got.family, FONTS[1]);
                }
                _ => panic!("样式必须跟着 op 走"),
            }

            /* 像素真的变了（不是空函数） */
            let px = std::slice::from_raw_parts(c.bits as *const u8, (w * h * 4) as usize);
            let painted = px.chunks_exact(4).filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0).count();
            assert!(painted > 300, "12 个工具合计只画了 {painted} 个像素");

            /* 直线必须保留拖动方向（和箭头同一个坑）：从右下拖到左上，
               起点仍是右下、终点仍是左上 —— 不能被 norm4 归一化成"左上→右下" */
            c.tool = Tool::Line;
            match c.make_op((300, 250), (100, 60), &[]) {
                Some(Op::Line(p0, p1, _, _)) => {
                    assert_eq!(p0, (300, 250), "直线起点被改了");
                    assert_eq!(p1, (100, 60), "直线方向不能被 norm4 吃掉");
                }
                _ => panic!("直线没生成 Op::Line"),
            }

            /* 箭头必须保留拖动方向：从右下拖到左上，终点就是左上。
               owner ③ 起 op 里多了 (head, tail) 两个端点样式，默认必须是
               「头=无 / 尾=箭头」—— 那正是 0.6.11 画出来的样子。 */
            c.tool = Tool::Arrow;
            match c.make_op((300, 250), (100, 60), &[]) {
                Some(Op::Arrow(p0, p1, _, _, head, tail)) => {
                    assert_eq!(p0, (300, 250));
                    assert_eq!(p1, (100, 60), "箭头方向不能被 norm4 吃掉");
                    assert_eq!(head, EndStyle::None, "默认头必须是「无」（0.6.11 的样子）");
                    assert_eq!(tail, EndStyle::Arrow, "默认尾必须是箭头");
                }
                _ => panic!("箭头没生成 Op::Arrow"),
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 布局与主题的确定性回归（这台多屏机器上 GUI 自动化坐标不可靠，靠它钉死）。
    ///
    /// ① 顺序：交付三连必须是 复制/贴图/保存，取消单独在末尾（设计稿 §05）；
    /// ② 绘制与命中共用步长：主条每个按钮、面板每一项的中心都要命回自己 ——
    ///    只改 `BTN_W` 一处而忘了改命中，用户看到的就是"点了没反应"；
    /// ③ 深浅两套色真的不同，且"外沿"和"内描边"不是同一个色（那样就少一层边界）。
    #[test]
    fn layout_and_palette_are_consistent() {
        unsafe {
            let (mut c, bmp) = mk_ctx(900, 260, Palette::dark());
            c.sel = Some([0, 0, 200, 150]); // 有选区工具栏才存在
            let bw = bar_total_w();
            c.bar = [(900 - bw) / 2, 200, bw, BAR_H];

            /* ① 顺序：16 格、2 条分隔线，动作区的顺序与实拍一致 */
            let acts: Vec<&str> = (0..c.bar_len())
                .filter_map(|i| match c.bar_item(i) {
                    BarKind::Act(a) => Some(a),
                    _ => None,
                })
                .collect();
            /* 实拍（`.workbuddy/s-bar.png`）：撤销 重做 ｜ 取消 贴图 保存 复制，
               末尾第 16 格是本轮加的「更多」（8 个扩展工具的入口） */
            assert_eq!(
                acts,
                vec!["undo", "redo", "cancel", "pin", "save", "copy", "more"],
                "动作区顺序必须是 撤销/重做 ｜ 取消/贴图/保存/复制/更多"
            );
            assert_eq!(BAR.len(), 16, "主条必须是 16 格（实拍 13 格 + 2 分隔槽 + 「更多」）");
            assert_eq!(
                BAR.iter().filter(|k| matches!(k, BarKind::Sep)).count(),
                2,
                "分隔线必须是 2 条（实拍在'橡皮擦之后'与'重做之后'）"
            );
            /* 布局宽度必须等于 14×40 + 2×5（实拍 530 + 「更多」格的 40） */
            assert_eq!(bar_total_w(), 14 * 40 + 2 * 5, "主条总宽要与实拍一致");

            /* ② 主条第 i 项中心必须命回第 i 项 */
            for i in 0..c.bar_len() {
                if matches!(c.bar_item(i), BarKind::Sep) {
                    continue;
                }
                let cx = c.bar_item_x(i) + bar_w(c.bar_item(i)) / 2;
                let cy = c.bar[1] + BAR_H / 2;
                assert_eq!(c.bar_hit(cx, cy), Some(i), "主条第 {i} 项中心没命中自己");
            }

            /* ③ **7 个工具全部可达**（含橡皮擦 —— 它在旧版是不可达的死路） */
            let tools: Vec<Tool> = (0..c.bar_len())
                .filter_map(|i| match c.bar_item(i) {
                    BarKind::Tool(t) => Some(t),
                    _ => None,
                })
                .collect();
            assert_eq!(tools.len(), 7, "主条必须正好 7 个工具格");
            for t in [
                Tool::Rect,
                Tool::Arrow,
                Tool::Pen,
                Tool::Marker,
                Tool::Mosaic,
                Tool::Text,
                /* 橡皮擦：这一版它**必须在主条上**（实拍第 7 格），否则又是死路 */
                Tool::Eraser,
            ] {
                assert!(tools.contains(&t), "{t:?} 不在主条上");
            }

            /* ③b 每个工具格点下去真的能选中它（`bar_tool_click` 的分派） */
            for t in tools {
                c.tool = Tool::Select;
                c.shape = Tool::Rect;
                c.bar_tool_click(t);
                let want = match t {
                    Tool::Rect => Tool::Rect,
                    _ => t,
                };
                assert_eq!(c.tool, want, "点 {t:?} 之后当前工具不对");
                /* 再点一次 = 回到 Select（主条上没有"选择"格，这是唯一的回头路） */
                c.bar_tool_click(t);
                assert_eq!(c.tool, Tool::Select, "再点一次 {t:?} 应该回到选择工具");
            }

            /* ④ 两套色 */
            let (d, l) = (Palette::dark(), Palette::light());
            assert_ne!(d.bg, l.bg, "深浅主题的面板底不能一样");
            assert_ne!(d.icon, l.icon, "深浅主题的图标墨色不能一样");
            for p in [d, l] {
                assert_ne!(p.edge_out, p.edge, "外沿与内描边同色 = 少一层边界");
                assert_ne!(p.bg, p.hover, "悬停底与面板底同色 = 看不出鼠标停在哪");
                assert_ne!(p.bg, p.active, "选中底与面板底同色 = 看不出当前工具");
            }

            /* ⑤ 没有选区时工具栏不该命中任何东西（它根本不画） */
            c.sel = None;
            assert_eq!(
                c.bar_hit(c.bar[0] + 20, c.bar[1] + BAR_H / 2),
                None,
                "没选区还能点中工具栏 = 会点到看不见的按钮"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 数一块矩形里"画过"的像素（RGBA 任一非 0）
    unsafe fn painted_in(c: &Ctx, r: [i32; 4]) -> i32 {
        let px = std::slice::from_raw_parts(c.bits, (c.w * c.h * 4) as usize);
        let mut n = 0;
        for y in r[1].max(0)..(r[1] + r[3]).min(c.h) {
            for x in r[0].max(0)..(r[0] + r[2]).min(c.w) {
                let o = ((y * c.w + x) * 4) as usize;
                if px[o] != 0 || px[o + 1] != 0 || px[o + 2] != 0 || px[o + 3] != 0 {
                    n += 1;
                }
            }
        }
        n
    }

    /// alpha 回归（2026-11-19 真机事故）：GDI 写字只写 RGB、不动 alpha 字节，
    /// 而覆盖层用 `UpdateLayeredWindow(ULW_ALPHA)` 上屏 —— alpha=0 的字在真机上
    /// **直接透出桌面**，看起来就是"字体显示不出来"。离屏预览存 BMP（忽略 alpha），
    /// 所以预览永远正常、只有装机才看得见。
    /// 这条测试盯住：工具栏 / 选项行 / 提示面板三块，画完之后 alpha 必须全是 255。
    #[test]
    fn text_panels_are_opaque() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1700, 640, Palette::dark());
            c.sel = Some([40, 40, 600, 300]);
            /* 选铅笔：主条 + 二级条（含色板与 GDI 写的字体名/字号）都会被画出来 */
            c.tool = Tool::Pen;
            c.render();
            c.draw_keys(); // render 里已经画过，这里再画一次确保 keys 矩形是这一帧的

            /* ② 文字工具的二级条：B / I / A / 字体名 / 字号全是 GDI 画的，
               这块最容易漏 `solidify`（真机上就是"字透底"） */
            c.tool = Tool::Text;
            c.render();

            let px = std::slice::from_raw_parts(c.bits, (c.w * c.h * 4) as usize);
            let (cw, ch) = (c.w, c.h);
            let check = |r: [i32; 4], name: &str| {
                let mut bad = 0;
                for y in r[1].max(0)..(r[1] + r[3]).min(ch) {
                    for x in r[0].max(0)..(r[0] + r[2]).min(cw) {
                        let o = ((y * cw + x) * 4) as usize;
                        if px[o + 3] != 255 {
                            bad += 1;
                        }
                    }
                }
                assert_eq!(bad, 0, "{name} 有 {bad} 个像素 alpha != 255（真机上会透底）");
            };
            check(c.bar, "工具栏");
            /* 文字二级条比铅笔那条宽得多（585 vs 244），两条都要单独查 */
            check(c.subbar, "文字二级条");
            check(c.keys, "提示面板");
            c.tool = Tool::Mosaic;
            c.render();
            check(c.subbar, "马赛克二级条");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// **AM-0004 新增测试 ④**：未选区提示条必须 ①不透明（有字的面板忘了 `solidify`
    /// 就会在真机上透底，而离屏 BMP 忽略 alpha → 预览永远看不出来，这是 2026-11-19 事故的同类）
    /// ②只在**没有选区**时出现 ③与顶部 `notice` **同槽互斥**。
    ///
    /// 三种处境都在这一条里判，因为它们的根因是同一个：`hint_layout` 的两条早退
    /// （`has_sel()` / `notice.is_some()`）与 `draw_hint` 的 `solidify`。
    #[test]
    fn hint_panel_is_opaque_and_only_when_no_sel() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1200, 420, Palette::dark());
            /* ① 无选区 + 无 notice：提示条必须出现，且矩形内 alpha 全 255 */
            c.sel = None;
            c.notice = None;
            c.render();
            assert!(c.hint[2] > 0, "无选区时提示条必须算得出来");
            assert_eq!(c.hint[1], 18, "提示条贴顶部 y=18");
            let px = std::slice::from_raw_parts(c.bits, (c.w * c.h * 4) as usize);
            let mut bad = 0;
            for y in c.hint[1].max(0)..(c.hint[1] + c.hint[3]).min(c.h) {
                for x in c.hint[0].max(0)..(c.hint[0] + c.hint[2]).min(c.w) {
                    let o = ((y * c.w + x) * 4) as usize;
                    if px[o + 3] != 255 {
                        bad += 1;
                    }
                }
            }
            assert_eq!(bad, 0, "提示条有 {bad} 个像素 alpha != 255（真机上会透底）");

            /* ② 有选区：必须消失（拖框一起手就没） */
            c.sel = Some([40, 40, 300, 200]);
            c.render();
            assert_eq!(c.hint, [0; 4], "有选区时提示条必须不画");

            /* ③ 有 notice：同槽互斥，notice 优先 */
            c.sel = None;
            c.show_notice("测试提示".into());
            c.hint_layout();
            assert_eq!(c.hint, [0; 4], "notice 可见时提示条必须让位（两者都占 y=18）");
            c.notice = None;

            /* ④ `over_ui` 必须认它（否则放大镜会盖在提示条上） */
            c.render();
            assert!(c.hint[2] > 0);
            let hx = c.hint[0] + c.hint[2] / 2;
            let hy = c.hint[1] + c.hint[3] / 2;
            assert!(c.over_ui(hx, hy), "提示条上必须让放大镜让位（over_ui 要认这块矩形）");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 「工具栏只在框选之后出现」整条渲染链路的回归（owner 2026-11-18 要求删掉 F1 时飘在
    /// 屏幕底部的那条空工具条）。这条必须走真实 `render()`：只测 `bar_hit` 测不出"画没画"。
    #[test]
    fn toolbar_only_appears_with_selection() {
        unsafe {
            /* 画布要够宽：工具栏约 570px，提示面板又在右下角，
               两者在窄画布上会重叠，数出来的像素就分不清是谁画的。 */
            let (mut c, bmp) = mk_ctx(1700, 500, Palette::dark());

            /* ① 没选区：F1 刚按下那一帧，工具栏位置必须是干净的 */
            c.sel = None;
            c.render();
            let bar = c.bar;
            assert_eq!(
                painted_in(&c, bar),
                0,
                "没框选却在 {:?} 画出了工具栏",
                bar
            );

            /* ② 框选之后：整条贴在选区下方，画满 */
            c.sel = Some([40, 40, 300, 200]);
            c.render();
            let bar = c.bar;
            assert!(
                bar[1] >= 240,
                "工具栏应该贴在选区下方，实际 y={}",
                bar[1]
            );
            assert!(
                painted_in(&c, bar) > 3000,
                "框选后工具栏只画了 {} 个像素",
                painted_in(&c, bar)
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 取色必须取**冻结帧**（`base`），不能取压暗后的 `bits` / `dim`；BGRA 通道顺序也要对。
    /// 这条盯的是"取到的颜色等于用户眼睛看到的颜色"——压暗层一旦被误读，色值会整体偏暗。
    #[test]
    fn loupe_reads_frozen_frame_bgra() {
        unsafe {
            let (mut c, bmp) = mk_ctx(40, 30, Palette::dark());
            for p in c.base.chunks_exact_mut(4) {
                p[0] = 10; // B
                p[1] = 20; // G
                p[2] = 250; // R
                p[3] = 255;
            }
            /* 合成缓冲压成纯黑：只要 `sample_base` 误读 `bits`/`dim`，这里立刻红 */
            let px = std::slice::from_raw_parts_mut(c.bits, (c.w * c.h * 4) as usize);
            for p in px.chunks_exact_mut(4) {
                p[0] = 0;
                p[1] = 0;
                p[2] = 0;
                p[3] = 255;
            }
            for p in c.dim.chunks_exact_mut(4) {
                p[0] = 0;
                p[1] = 0;
                p[2] = 0;
                p[3] = 255;
            }
            assert_eq!(c.sample_base(10, 10), (250, 20, 10), "BGRA 通道顺序错了");
            assert_eq!(
                c.sample_base(-99, -99),
                (250, 20, 10),
                "越界要夹到边缘，不能返回黑"
            );
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 插入图片的缩放与落位（纯逻辑，不碰文件/GDI）。
    ///
    /// 这三个数就是这条功能最容易回归的地方：大图必须被屏幕短边 80% 卡住、
    /// 小图不许放大、落点靠边时要夹进选区而不是画到屏幕外面。
    #[test]
    fn insert_image_scales_and_centers() {
        let cap = img_cap_edge(1920, 1080);
        assert_eq!(cap, 864, "1080 的 80%");

        /* 大图：4000×2000 → 长边 864，比例 2:1 不变 */
        let (w, h) = am_core::imgops::fit_dims(4000, 2000, 1920, 1080, cap);
        assert_eq!((w, h), (864, 432));
        let r = image_place(w as i32, h as i32, 960, 540, [0, 0, 1920, 1080]);
        assert_eq!(r, [528, 324, 864, 432], "落点要以点击处为中心");

        /* 小图：只缩不放 */
        let (w2, h2) = am_core::imgops::fit_dims(120, 60, 1920, 1080, cap);
        assert_eq!((w2, h2), (120, 60));

        /* 选区比屏幕小：先被选区宽卡住 */
        let (w3, h3) = am_core::imgops::fit_dims(4000, 2000, 400, 300, cap);
        assert_eq!((w3, h3), (400, 200));

        /* 点在选区左上角：图片不能溢出选区 */
        let r2 = image_place(200, 100, 5, 5, [0, 0, 400, 300]);
        assert_eq!(r2, [0, 0, 200, 100]);
    }

    /// 超限拒绝：8193 的单边、以及超过 64MP 的像素数都要在**解码前**被挡掉。
    #[test]
    fn insert_image_rejects_oversize() {
        assert!(am_core::imgops::img_dims_ok(1920, 1080).is_ok());
        assert!(am_core::imgops::img_dims_ok(8000, 8000).is_ok(), "恰好 64MP 允许");
        assert!(am_core::imgops::img_dims_ok(8192, 8192).is_err(), "67MP 超像素上限");
        assert!(am_core::imgops::img_dims_ok(8193, 10).is_err(), "单边超 8192");
        assert!(am_core::imgops::img_dims_ok(0, 100).is_err(), "0 尺寸要拒绝");
    }

    /// 像素落盘这一层也要钉住：`draw_image` 必须按 BGRA 写、半透明要按 alpha 混，
    /// 否则插进来的图会红蓝互换（截图里最刺眼的一类错）。
    #[test]
    fn insert_image_draws_bgra_and_blends() {
        unsafe {
            let (mut c, bmp) = mk_ctx(20, 20, Palette::dark());
            let px = vec![
                10, 20, 30, 255, // 不透明像素：B=10 G=20 R=30
                40, 50, 60, 128, // 半透明：B=40 G=50 R=60
            ];
            let im = ImgOp {
                x: 3,
                y: 4,
                w: 2,
                h: 1,
                px: std::sync::Arc::new(px),
            };
            c.draw_op(&Op::Image(im));
            let s = std::slice::from_raw_parts(c.bits, (20 * 20 * 4) as usize);
            let o = ((4 * 20) + 3) * 4;
            assert_eq!(&s[o..o + 3], &[10, 20, 30], "BGRA 通道顺序被写反了");
            assert_eq!(s[o + 3], 255);
            /* 半透明像素混在黑色底上：40*128/255≈20、50*128/255≈25、60*128/255≈30 */
            let o2 = ((4 * 20) + 4) * 4;
            assert_eq!(&s[o2..o2 + 3], &[20, 25, 30], "alpha 混合没按 255 归一");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* =============== QA 补测（AM-0005「15 格主条 + 二级选项条」验收） ===============

       补的是验收清单里**原有测试没钉住**的四类东西，不是重复：
       ① 15 格逐格命中，尤其"分隔槽中心必须命中槽自己、不许漏到相邻格"——
          原有 `layout_and_palette_are_consistent` 把 `Sep` 整格 `continue` 掉了；
       ② "点主条那一格 → 二级条长出来"这条**点击链路**（原有测试直接改 `c.tool`）；
       ③ 滚轮三个落点（强度 / 字号 / 线宽）互不串 —— 原来一条都没有；
       ④ 复制格的 ▾ **必须画在这一格里**（原来只验了热区能点，没验画在哪）。

       断言全是"真实行为"，没有一条为了让测试变绿而放宽。 */

    /// 取 BGRA 三元组（与 `put` 的写入顺序一致），返回 (B, G, R)
    unsafe fn bgr(c: &Ctx, x: i32, y: i32) -> (u8, u8, u8) {
        let o = ((y as usize) * (c.w as usize) + x as usize) * 4;
        (*c.bits.add(o), *c.bits.add(o + 1), *c.bits.add(o + 2))
    }

    /// ① 主条 15 格：每格中心 / 左右内侧 1px 都必须命中自己；
    /// 分隔槽（5px）中心必须命中"槽"，不许漏到相邻格；相邻格的边界像素归属正确。
    #[test]
    fn every_bar_cell_hits_itself_and_separators_do_not_leak() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1200, 600, Palette::dark());
            c.sel = Some([100, 100, 400, 200]);
            let bw = bar_total_w();
            c.bar = [(1200 - bw) / 2, 300, bw, BAR_H];
            c.tool = Tool::Select;

            assert_eq!(c.bar_len(), 16, "主条必须是 16 格");
            assert_eq!(bw, 14 * BTN_W + 2 * SEP_W, "总宽必须等于 14 格 + 2 槽");

            let my = c.bar[1] + BAR_H / 2;
            for i in 0..c.bar_len() {
                let k = c.bar_item(i);
                let ix = c.bar_item_x(i);
                let iw = bar_w(k);
                let want_w = if matches!(k, BarKind::Sep) { SEP_W } else { BTN_W };
                assert_eq!(iw, want_w, "第 {i} 格（{k:?}）宽度不对");

                /* 中心 + 左右最内侧一个像素：三处都必须是它自己 */
                for x in [ix, ix + iw / 2, ix + iw - 1] {
                    assert_eq!(
                        c.bar_hit(x, my),
                        Some(i),
                        "第 {i} 格（{k:?}）在 x={x}（相对 {}) 没命中自己",
                        ix - c.bar[0]
                    );
                }
                /* 边界归属：ix-1 属于上一格，ix+iw 属于下一格（差 1px 就是"点错格"） */
                if i > 0 {
                    assert_eq!(c.bar_hit(ix - 1, my), Some(i - 1), "第 {i} 格左边界外 1px");
                }
                if i + 1 < c.bar_len() {
                    assert_eq!(c.bar_hit(ix + iw, my), Some(i + 1), "第 {i} 格右边界外 1px");
                }
                /* 分隔槽：整条 5px 都是槽，尤其两个内侧像素不能被邻居吃掉 */
                if matches!(k, BarKind::Sep) {
                    for x in ix + 1..ix + iw - 1 {
                        assert_eq!(
                            c.bar_hit(x, my),
                            Some(i),
                            "分隔槽（第 {i} 格）x={x} 漏到了邻居格"
                        );
                    }
                }
            }
            /* 条外（上/下各 1px）不命中 */
            assert_eq!(c.bar_hit(c.bar[0] + 20, c.bar[1] - 1), None);
            assert_eq!(c.bar_hit(c.bar[0] + 20, c.bar[1] + BAR_H), None);

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ② 点主条的工具格 → `Ctx::subbar` 真的按那个工具长出来：格数、宽度、
    /// 每格中心命中都要对；再点一次同一格 = 回到选择工具、二级条消失。
    #[test]
    fn clicking_each_tool_cell_builds_its_subbar() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1400, 900, Palette::dark());
            c.sel = Some([40, 40, 700, 400]);
            let bw = bar_total_w();
            c.bar = [(1400 - bw) / 2, 300, bw, BAR_H];

            /* 实拍口径的格数：形状 8、箭头 7、铅笔 4、荧光笔 5、马赛克 6、文字 8、橡皮 2 */
            for (t, want_n) in [
                (Tool::Rect, 8usize),
                (Tool::Arrow, 7),
                (Tool::Pen, 4),
                (Tool::Marker, 5),
                (Tool::Mosaic, 6),
                (Tool::Text, 8),
                (Tool::Eraser, 2),
            ] {
                c.tool = Tool::Select;
                c.shape = Tool::Rect;
                c.subbar = [0; 4];

                /* 走真实点击链路：bar_hit → bar_item → bar_tool_click */
                let i = (0..c.bar_len())
                    .find(|i| matches!(c.bar_item(*i), BarKind::Tool(tt) if tt == t))
                    .unwrap_or_else(|| panic!("主条上没有 {t:?} 这一格"));
                let x = c.bar_item_x(i) + BTN_W / 2;
                let y = c.bar[1] + BAR_H / 2;
                let hit = c.bar_hit(x, y).expect("工具格点不到");
                assert_eq!(hit, i);
                match c.bar_item(hit) {
                    BarKind::Tool(tt) => c.bar_tool_click(tt),
                    other => panic!("第 {i} 格不是工具格：{other:?}"),
                }
                assert_ne!(c.tool, Tool::Select, "点了 {t:?} 之后工具没切过去");

                c.subbar_layout();
                let (items, total) = c.subbar_items();
                assert_eq!(items.len(), want_n, "{t:?} 二级条格数不对");
                assert_eq!(items.len(), c.kinds_of(c.tool).len(), "{t:?} 排布与种类数不一致");
                assert_eq!(c.subbar[2], total, "{t:?} 存下来的宽度与排布不同源");
                assert!(c.subbar[2] > 0, "{t:?} 二级条宽度是 0");
                assert_eq!(c.subbar[3], SUB_H, "{t:?} 二级条高度必须与主条一致");
                assert!(
                    c.subbar[1] >= c.bar[1] + BAR_H,
                    "{t:?} 二级条压在主条上了（两条会互相盖住）"
                );

                for (n, (k, r)) in items.iter().enumerate() {
                    let cx = c.subbar[0] + r[0] + r[2] / 2;
                    let cy = c.subbar[1] + r[1] + r[3] / 2;
                    assert_eq!(
                        c.subbar_hit(cx, cy),
                        Some(*k),
                        "{t:?} 第 {n} 格（{k:?}）中心没命中自己"
                    );
                }

                /* 再点一次同一格 = 回到 `Select`，二级条随之收掉 */
                c.bar_tool_click(t);
                assert_eq!(c.tool, Tool::Select, "再点一次 {t:?} 应回到选择工具");
                c.subbar_layout();
                assert_eq!(c.subbar[2], 0, "{t:?} 回到选择工具后二级条必须消失");
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ③ 滚轮的三个落点互不串（`WM_MOUSEWHEEL` 的分派判据就是这三条）：
    /// · 落在滑块 / 数值上 → 强度；
    /// · 落在字号框 / A 钮上 → 字号档位；
    /// · 落在二级条其它格或主条上 → **什么线宽都不改**；
    /// · 只有"选区内、离开所有面板"那一点才落到改线宽。
    #[test]
    fn wheel_targets_strength_size_and_width_never_cross() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1400, 900, Palette::dark());
            c.sel = Some([60, 60, 700, 400]);
            let bw = bar_total_w();
            c.bar = [(1400 - bw) / 2, 500, bw, BAR_H];

            /* ① 马赛克：滑块 = 强度（1..=10），并且它落在 UI 上（不会跑去改线宽） */
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            let sl = c.sub_rect(SubKind::Slider).expect("马赛克必须有强度滑块");
            assert_eq!(c.slider_value(sl, sl[0]), 1, "滑块最左必须是 1");
            assert_eq!(c.slider_value(sl, sl[0] + sl[2]), 10, "滑块最右必须是 10");
            let mid = c.slider_value(sl, sl[0] + sl[2] / 2);
            assert!((1..=10).contains(&mid), "滑块中点换算出 {mid}");
            let val = c.sub_rect(SubKind::Value).expect("马赛克必须有数值格");
            for r in [sl, val] {
                let (x, y) = (r[0] + r[2] / 2, r[1] + r[3] / 2);
                assert!(
                    matches!(c.subbar_hit(x, y), Some(SubKind::Slider) | Some(SubKind::Value)),
                    "滑块 / 数值格没命中自己"
                );
                assert!(c.over_ui(x, y), "二级条上的点必须算 UI（否则滚轮会改线宽）");
            }
            /* 马赛克二级条里不该有字号控件（两条路径不可能同时命中） */
            assert!(c.sub_rect(SubKind::FontSize).is_none());
            assert!(c.sub_rect(SubKind::SizeA).is_none());

            /* ② 文字：字号框 = 档位；这一条里既没有滑块也没有数值格（强度不会被碰） */
            c.tool = Tool::Text;
            c.subbar_layout();
            let fs = c.sub_rect(SubKind::FontSize).expect("文字必须有字号框");
            assert_eq!(
                c.subbar_hit(fs[0] + fs[2] / 2, fs[1] + fs[3] / 2),
                Some(SubKind::FontSize)
            );
            assert!(c.over_ui(fs[0] + fs[2] / 2, fs[1] + fs[3] / 2));
            assert!(c.sub_rect(SubKind::Slider).is_none(), "文字二级条里不该有强度滑块");

            /* ③ 任意工具的任意一格：要么被二级条吃掉，要么在主条上 —— 都不会改线宽 */
            for t in [
                Tool::Rect,
                Tool::Arrow,
                Tool::Pen,
                Tool::Marker,
                Tool::Mosaic,
                Tool::Text,
                Tool::Eraser,
            ] {
                c.tool = t;
                c.subbar_layout();
                let (items, _) = c.subbar_items();
                for (k, r) in &items {
                    let (x, y) = (c.subbar[0] + r[0] + r[2] / 2, c.subbar[1] + r[1] + r[3] / 2);
                    assert!(
                        c.subbar_hit(x, y).is_some() && c.over_ui(x, y),
                        "{t:?} 的 {k:?} 格没被 UI 吃掉 → 滚轮会误改线宽"
                    );
                }
            }
            /* 主条每一格也一样 */
            for i in 0..c.bar_len() {
                let x = c.bar_item_x(i) + bar_w(c.bar_item(i)) / 2;
                assert!(
                    c.over_ui(x, c.bar[1] + BAR_H / 2),
                    "主条第 {i} 格不算 UI → 滚轮会误改线宽"
                );
            }

            /* ④ 选区内、离开所有面板：这里才是改线宽的**唯一**活路径 */
            let (px, py) = (c.sel.unwrap()[0] + 30, c.sel.unwrap()[1] + 30);
            assert!(!c.over_ui(px, py), "选区内空白处不该算 UI");
            assert_eq!(c.subbar_hit(px, py), None, "选区内空白处不该命中二级条");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ④ 复制格：热区是右侧 14px（左段 = 直接复制），▾ **必须画在这一格里面**。
    ///
    /// 后半句是这条测试的重点：只验"点右段能展开菜单"会漏掉"▾ 画到别处去了"——
    /// 那种错在离屏预览里是一颗飘在截图上的小箭头，肉眼像噪点。
    #[test]
    fn copy_chevron_lives_inside_the_copy_cell() {
        unsafe {
            let (w, h) = (1200i32, 600i32);
            let pal = Palette::dark();
            let (mut c, bmp) = mk_ctx(w, h, pal);
            c.sel = Some([100, 100, 400, 200]);
            let bw = bar_total_w();
            c.bar = [(w - bw) / 2, 300, bw, BAR_H];
            c.tool = Tool::Select;

            let i = (0..c.bar_len())
                .find(|i| matches!(c.bar_item(*i), BarKind::Act("copy")))
                .expect("主条上必须有复制格");
            let ix = c.bar_item_x(i);
            let top = c.bar[1];
            let mid = top + BAR_H / 2;

            /* 热区：右 14px 展开菜单，左 26px 直接复制 */
            assert!(
                c.copy_more_hit(ix + BTN_W - Ctx::COPY_MORE_W, mid),
                "右段起点必须展开菜单"
            );
            assert!(c.copy_more_hit(ix + BTN_W - 1, mid), "右段最后一个像素也是热区");
            assert!(
                !c.copy_more_hit(ix + BTN_W - Ctx::COPY_MORE_W - 1, mid),
                "左段最后一像素必须还是「直接复制」，不许被 ▾ 抢走"
            );
            assert!(!c.copy_more_hit(ix + 4, mid), "左段不该是展开菜单");
            assert!(!c.copy_more_hit(ix + BTN_W - 2, top - 1), "条外不算热区");
            assert!(!c.copy_more_hit(ix + BTN_W - 2, top + BAR_H), "条外不算热区");

            /* 常态（不悬停、不悬停右段）：右段必须是干净的面板底 —— 实拍里没有 ▾。
               取样区避开条**自身的圆角**（复制格在最右端，3px 圆角会削掉 2 个像素）：
               横向让到右边界内 2px、纵向让到上下各 4px，中间那块必须与面板底一致。 */
            let (rx0, rx1) = (ix + BTN_W - Ctx::COPY_MORE_W + 2, ix + BTN_W - 2);
            let (ry0, ry1) = (top + 4, top + BAR_H - 4);
            fill_solid(&c, w, h, 0x808080);
            c.hover = None;
            c.more_hover = false;
            c.draw_bar();
            let cell_bg = bgr(&c, ix + 2, top + 2);
            let mut ink0 = 0;
            for y in ry0..ry1 {
                for x in rx0..rx1 {
                    if bgr(&c, x, y) != cell_bg {
                        ink0 += 1;
                    }
                }
            }
            assert_eq!(ink0, 0, "常态下复制格右段不该有任何像素（实拍没有 ▾）");

            /* 悬停右段：▾ 必须出现在**这一格**的右段里 */
            c.more_hover = true;
            c.draw_bar();
            let cell_bg = bgr(&c, ix + 2, top + 2);
            let mut ink = 0;
            let mut min_y = i32::MAX;
            let mut max_y = i32::MIN;
            for y in ry0..ry1 {
                for x in rx0..rx1 {
                    if bgr(&c, x, y) != cell_bg {
                        ink += 1;
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            assert!(ink >= 6, "悬停右段时 ▾ 没画出来（只画了 {ink} 个像素）");
            assert!(
                min_y >= top && max_y < top + BAR_H,
                "▾ 画出了复制格（y ∈ {min_y}..={max_y}，格子是 {top}..{}）",
                top + BAR_H
            );

            /* 更关键的一条：**主条以外的区域一个像素都不许被画**。
               `(y + h) / 2` 这类"取中点"写错时，▾ 会跑到条外的画面上。 */
            let above_y = (top + BAR_H) / 2; // 写错时的落点（正中偏上）
            for y in above_y - 8..above_y + 8 {
                for x in ix..ix + BTN_W {
                    assert_eq!(
                        bgr(&c, x, y),
                        (0x80, 0x80, 0x80),
                        "主条外的 ({x},{y}) 被画脏了 —— ▾ 的 y 算错了"
                    );
                }
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤ 字体 / 字号下拉：贴**那一格**下沿 2px、右边界不出屏；竖向可翻到格子上方。
    #[test]
    fn dropdown_anchors_to_its_cell_and_stays_on_screen() {
        unsafe {
            let (mut c, bmp) = mk_ctx(1400, 900, Palette::dark());
            c.sel = Some([40, 40, 700, 300]);
            let bw = bar_total_w();
            c.tool = Tool::Text;

            /* 横向：主条摆在几个不同位置，下拉都必须留在屏内、且贴着自己那一格 */
            for bar_x in [4, 300, 700, 1400 - bw - 4] {
                c.bar = [bar_x, 300, bw, BAR_H];
                c.subbar_layout();
                let fs = c.sub_rect(SubKind::FontSize).expect("文字必须有字号框");
                c.drop = Some(DropKind::Size);
                c.drop_hover = None;
                c.drop_layout();
                assert!(c.drop_rect[2] > 0, "字号下拉没算出来");
                assert_eq!(c.drop_rect[2], DROP_W, "下拉宽度必须是 DROP_W");
                assert!(
                    c.drop_rect[0] >= 4 && c.drop_rect[0] + c.drop_rect[2] <= c.w,
                    "下拉右边界出屏：x={} w={} 屏宽={}",
                    c.drop_rect[0],
                    c.drop_rect[2],
                    c.w
                );
                assert_eq!(
                    c.drop_rect[1],
                    fs[1] + fs[3] + 2,
                    "下拉必须紧贴字号框下沿 2px"
                );
                /* 每一项都能命中（几何与绘制同源） */
                for i in 0..c.drop_items(DropKind::Size).len() {
                    let y = c.drop_rect[1] + DROP_PAD + i as i32 * DROP_ITEM_H + DROP_ITEM_H / 2;
                    assert_eq!(
                        c.drop_hit(c.drop_rect[0] + c.drop_rect[2] / 2, y),
                        Some(i),
                        "第 {i} 项没命中"
                    );
                }
                c.drop = None;
            }

            /* 竖向翻转：字号框离屏底只剩一点时，下拉必须落到它**上方** */
            c.bar = [300, 900 - BAR_H - 46, bw, BAR_H];
            c.subbar_layout();
            let fs = c.sub_rect(SubKind::FontSize).expect("文字必须有字号框");
            c.drop = Some(DropKind::Size);
            c.drop_layout();
            assert!(
                c.drop_rect[1] + c.drop_rect[3] <= fs[1],
                "下方放不下时下拉必须翻到字号框上方"
            );
            assert!(c.drop_rect[1] >= 4, "翻上去也不能出屏");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑥ 交付动作词表是封闭的：主条 / 菜单里出现的每个 action 都必须是
    /// `am_snip_finish` 认得的那个（写错 = "点了保存什么都没发生"）。
    #[test]
    fn delivery_action_vocabulary_is_closed() {
        /* 主条动作只有这 7 个；`undo` / `redo` / `cancel` / `more` 在覆盖层内就地处理
           （`more` 只开合「更多」面板，不进交付链路） */
        let bar_acts: Vec<&str> = BAR
            .iter()
            .filter_map(|k| match k {
                BarKind::Act(a) => Some(*a),
                _ => None,
            })
            .collect();
        assert_eq!(bar_acts.len(), 7, "主条动作格必须是 7 个");
        for a in &bar_acts {
            assert!(
                ["undo", "redo", "cancel", "pin", "save", "copy", "more"].contains(a),
                "主条上有没登记的动作：{a}"
            );
        }
        for a in ["copy", "save", "pin", "cancel"] {
            assert!(bar_acts.contains(&a), "主条上少了 {a} 这一格");
        }

        /* 菜单 4 行：全部走 `deliver_to` → action 直接进 `am_snip_finish` */
        let menu_acts: Vec<&str> = MENU_ITEMS.iter().map(|m| m.2).collect();
        for a in &menu_acts {
            assert!(
                ["copy", "save", "saveas", "peek"].contains(a),
                "菜单里有 `am_snip_finish` 不认识的 action：{a}"
            );
        }
        let uniq: std::collections::HashSet<&str> = menu_acts.iter().copied().collect();
        assert_eq!(uniq.len(), menu_acts.len(), "菜单里有两行做同一件事");

        /* 二级入口：action 必须与 `main.rs` 共用的常量一致（D-2） */
        assert_eq!(ACTION_TO_BOARD, "board");
        assert_eq!(
            MENU_TAIL[0].2, ACTION_TO_BOARD,
            "「加到灵感板」的 action 与共享常量不一致，交付会静默走成保存"
        );
        assert!(!menu_acts.contains(&ACTION_TO_BOARD), "board 只走二级入口那一条");
    }

    /* ================= AM-0006：指针 + 滚轮调粗细 =================

       这两件事在 0.6.9 的实机上都"没反应"，而它们恰好是**最难手测**的两类：
       指针要动鼠标看形状、滚轮要滚一下看线宽，都没法用离屏 BMP 复核。
       所以判据全部落在两个纯函数上：
       · `wheel_at` —— 这一下滚轮改了谁；
       · `cursor_kind_at` —— 这一刻该用哪支指针。 */

    /// 造一块 1400×900 的画布：选区在左上（60,60 → 760,460），主条在它下方。
    /// 屏幕中段（约 200..460）离快捷键面板（右下）和提示卡（顶部）都很远 ——
    /// 那两个矩形也被 `over_ui` 算作 UI，贴太近会把断言搅浑。
    pub(super) unsafe fn wheel_ctx() -> (Box<Ctx>, isize) {
        let (mut c, bmp) = mk_ctx(1400, 900, Palette::dark());
        c.sel = Some([60, 60, 700, 400]);
        c.areas = vec![[60, 60, 700, 400]];
        let bw = bar_total_w();
        c.bar = [(1400 - bw) / 2, 500, bw, BAR_H];
        c.tool = Tool::Select;
        c.subbar_layout();
        (c, bmp)
    }

    /// ⑤-a 滚轮三路互不串：滑块 → 强度；字号框 → 档位；其余任何位置 → 线宽。
    ///
    /// 这一条钉的是"串台"：三者共用一个 match 时，改一处判据就可能让
    /// "滚滑块"顺手把线宽改了 —— 用户看不出是哪个动作干的，只觉得"滚轮乱跳"。
    ///
    /// **AM-0007 修 1 的订正**：本测试原来 ④⑤ 两条写的是"主条上 / 二级条其它格上
    /// 滚轮什么都不改"，那正是 owner 报的"滚轮会卡住"的**代码形态**（判据把
    /// 选区正下方那两条全划成了"吃掉"）。行为已按 owner 要求反转成
    /// "除滑块/字号/浮层卡片之外一律改线宽"，所以这两条断言跟着反转 ——
    /// 不是为了让测试变绿，而是旧断言编码的正是要被修掉的那个行为。
    #[test]
    fn wheel_at_three_targets_never_cross() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();

            /* ① 选区内空白 = 线宽（主条上没有粗细胶囊，这是唯一入口） */
            let (px, py) = (200, 200);
            assert!(!c.over_ui(px, py), "选区内空白不该算 UI");
            let (w0, s0, t0) = (c.width, c.strength, c.text_sel);
            assert!(c.wheel_at(px, py, 1, false), "选区内滚轮必须改线宽");
            assert_eq!(c.width, w0 + 1, "滚轮上滚一格 = 线宽 +1");
            assert_eq!((c.strength, c.text_sel), (s0, t0), "改线宽不许碰强度/字号");
            /* 反馈必须给：主条上没有粗细显示，没有这句用户无法判断滚轮生没生效。
               AM-0006 第二版：文案要**自解释** —— 此刻工具是 Select（不消费线宽），
               所以必须带"切画笔生效"，否则用户看到"有反应、画面没变"会判定坏了。 */
            let (msg, _) = c.notice.clone().expect("改线宽必须弹一句反馈");
            assert_eq!(
                msg,
                format!("线宽 {}（切画笔生效）", c.width),
                "不消费线宽的工具上，文案要写清什么时候生效"
            );
            assert_eq!(c.notice_ttl, WIDTH_NOTICE_MS, "这句只活 900ms，不能占着屏幕");
            assert!(c.notice_at.is_some(), "反馈要浮在光标旁，不是顶部横幅");
            /* 换成真正消费线宽的工具 → 文案回到最短形式，不吓人 */
            c.tool = Tool::Pen;
            c.subbar_layout();
            assert!(c.wheel_at(px, py, 1, false));
            let (msg, _) = c.notice.clone().expect("改线宽必须弹一句反馈");
            assert_eq!(msg, format!("线宽 {}", c.width), "画笔下文案不该再带后缀");
            c.tool = Tool::Select;
            c.subbar_layout();
            /* Shift 加速到 4px */
            let before = c.width;
            assert!(c.wheel_at(px, py, 1, true));
            assert_eq!(c.width, (before + 4).min(W_MAX), "Shift+滚轮 = 4px 一档");
            /* 幅度要跟着 ticks 走（QA 一轮指出）：一次折出 3 格就得走 3 步 */
            let before = c.width;
            assert!(c.wheel_at(px, py, 3, false));
            assert_eq!(c.width, (before + 3).min(W_MAX), "ticks=3 必须走 3 步，不是 1 步");
            assert!(c.wheel_at(px, py, -2, false));
            assert_eq!(c.width, (before + 1).min(W_MAX), "ticks=-2 必须退 2 步");

            /* ② 二级条的滑块 / 数值格 = 强度 */
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            let sl = c.sub_rect(SubKind::Slider).expect("马赛克必须有强度滑块");
            let val = c.sub_rect(SubKind::Value).expect("马赛克必须有数值格");
            for r in [sl, val] {
                let (x, y) = (r[0] + r[2] / 2, r[1] + r[3] / 2);
                let (w0, s0, t0) = (c.width, c.strength, c.text_sel);
                assert!(c.wheel_at(x, y, 1, false), "滑块上滚轮必须改强度");
                assert_eq!(c.strength, (s0 + 1).min(10));
                assert_eq!((c.width, c.text_sel), (w0, t0), "改强度不许串到线宽/字号");
            }

            /* ③ 二级条的字号框 = 档位 */
            c.tool = Tool::Text;
            c.subbar_layout();
            let fs = c.sub_rect(SubKind::FontSize).expect("文字必须有字号框");
            let (x, y) = (fs[0] + fs[2] / 2, fs[1] + fs[3] / 2);
            let (w0, s0, t0) = (c.width, c.strength, c.text_sel);
            assert!(c.wheel_at(x, y, 1, false), "字号框上滚轮必须改档位");
            assert_eq!(c.text_sel, (t0 + 1).min(TEXT_SIZES.len() - 1));
            assert_eq!((c.width, c.strength), (w0, s0), "改字号不许串到线宽/强度");

            /* ④ 主条上：**改线宽**（AM-0007 修 1：滚轮就是线宽的唯一入口，
               主条上没有粗细胶囊；以前这里被整条吃掉，owner 的体感就是"卡住"） */
            /* 15 格每格 +1，先把线宽压回低位，否则会在半路顶到 W_MAX
               （到顶之后 `wheel_at` 依约返回 false，测的就不是"主条"了） */
            c.width = 3;
            for i in 0..c.bar_len() {
                let x = c.bar_item_x(i) + bar_w(c.bar_item(i)) / 2;
                let y = c.bar[1] + BAR_H / 2;
                let (w0, s0, t0) = (c.width, c.strength, c.text_sel);
                assert!(c.wheel_at(x, y, 1, false), "主条第 {i} 格上滚轮必须改线宽");
                assert_eq!(c.width, (w0 + 1).min(W_MAX), "主条第 {i} 格上没走到线宽");
                assert_eq!(
                    (c.strength, c.text_sel),
                    (s0, t0),
                    "主条第 {i} 格上串到了强度/字号"
                );
            }

            /* ⑤ 二级条上的其它格（色板 / 形态开关 / 笔尖预览…）：同样**改线宽**，
               一个"吃掉"的例外都不许有 —— 二级条就在选区正下方，是手最常停的地方 */
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            c.width = 3;
            let (items, _) = c.subbar_items();
            for (k, r) in &items {
                if matches!(
                    k,
                    SubKind::Slider | SubKind::Value | SubKind::FontSize | SubKind::SizeA
                ) {
                    continue;
                }
                let (x, y) = (c.subbar[0] + r[0] + r[2] / 2, c.subbar[1] + r[1] + r[3] / 2);
                let (w0, s0, t0) = (c.width, c.strength, c.text_sel);
                assert!(c.wheel_at(x, y, 1, false), "{k:?} 格上滚轮必须改线宽");
                assert_eq!(c.width, (w0 + 1).min(W_MAX), "{k:?} 格上没走到线宽");
                assert_eq!((c.strength, c.text_sel), (s0, t0), "{k:?} 格上串台了");
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-b 夹到边界之后**值不再变、也不再弹反馈**。
    ///
    /// 后半句不是洁癖：到顶了还一直弹"线宽 24"，用户会以为滚轮在动只是没生效 ——
    /// 那正是这次要消灭的观感。
    #[test]
    fn wheel_at_clamps_at_both_ends() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();

            /* ① 连续上滚：3 → W_MAX 之后停住 */
            c.width = 3;
            c.notice = None;
            for _ in 0..(W_MAX + 10) {
                c.wheel_at(200, 200, 1, false);
            }
            assert_eq!(c.width, W_MAX, "上滚必须停在 W_MAX");
            c.notice = None;
            assert!(!c.wheel_at(200, 200, 1, false), "到顶后这一下不该算消费");
            assert_eq!(c.width, W_MAX);
            assert!(c.notice.is_none(), "到顶后不该再弹「线宽 24」");

            /* ② 连续下滚：W_MAX → W_MIN 之后停住 */
            for _ in 0..(W_MAX + 10) {
                c.wheel_at(200, 200, -1, false);
            }
            assert_eq!(c.width, W_MIN, "下滚必须停在 W_MIN");
            c.notice = None;
            assert!(!c.wheel_at(200, 200, -1, false), "到底后这一下不该算消费");
            assert_eq!(c.width, W_MIN);
            assert!(c.notice.is_none(), "到底后不该再弹提示");

            /* ③ 强度 1..=10 同样夹住（二级条滑块） */
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            let sl = c.sub_rect(SubKind::Slider).expect("马赛克必须有强度滑块");
            let (x, y) = (sl[0] + sl[2] / 2, sl[1] + sl[3] / 2);
            c.strength = 10;
            assert!(!c.wheel_at(x, y, 3, false), "强度到 10 之后不该再算消费");
            assert_eq!(c.strength, 10);
            c.strength = 1;
            assert!(!c.wheel_at(x, y, -1, false), "强度到 1 之后不该再算消费");
            assert_eq!(c.strength, 1);

            /* ④ 字号档位夹在两端（不会回绕成"最大→最小"） */
            c.tool = Tool::Text;
            c.subbar_layout();
            let fs = c.sub_rect(SubKind::FontSize).expect("文字必须有字号框");
            let (x, y) = (fs[0] + fs[2] / 2, fs[1] + fs[3] / 2);
            c.text_sel = 0;
            assert!(!c.wheel_at(x, y, -1, false));
            assert_eq!(c.text_sel, 0, "字号最小时再下滚不许回绕");
            c.text_sel = TEXT_SIZES.len() - 1;
            assert!(!c.wheel_at(x, y, 1, false));
            assert_eq!(c.text_sel, TEXT_SIZES.len() - 1, "字号最大时再上滚不许回绕");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= AM-0007 修 1 / 修 2 的新判据 =================
       两个 bug 都有"离屏能证一半"的性质：
       · 滚轮：判据全在 `wheel_at` 里，可以逐路断言（位置 → 改了谁）；
       · 胶囊落点：`bubble_layout` 是纯函数，四种摆放各算一次就能断言"不压 UI / 不出屏"；
       · 输入框：几何（`text_edit_rect`）与配色选择（`edit_fill`）可测，
         **但"真的显示出来了"只能人眼看** —— 那取决于 ULW 子窗口是否合成，
         离屏 DIB 里没有窗口树这个概念。测试里不假装能证它。 */

    /// 胶囊落在哪 = 与 `draw_notice` 同一个算法（这里只是把 `tw` 算出来）。
    fn capsule_of(c: &Ctx, msg: &str) -> [i32; 4] {
        let (mx, my) = c.notice_at.expect("这句提示必须挂在光标旁");
        let tw = ((msg.chars().count() as i32) * 13 + 10 * 2 + 16).min((c.w - 40).max(120));
        bubble_layout(mx, my, tw, 28, c.w, c.h, &c.notice_avoid())
    }

    /// ⑦ 主条 / 二级条上的滚轮**必须改线宽**，而且弹出来的胶囊不许压住 UI。
    ///
    /// owner 原话「滚轮控制粗细有时候会卡住」—— 位置就是这里：选区正下方的主条和
    /// 二级条。老判据把这两条整块划成"吃掉"，所以滚轮在那儿完全没反应；
    /// 加上胶囊又恰好画在光标右下、正糊在二级条上，看起来就是"东西卡住了"。
    #[test]
    fn wheel_on_toolbars_changes_width_and_capsule_avoids_ui() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.tool = Tool::Pen;
            c.subbar_layout();

            /* ① 主条第 5 格正中（选区正下方最常见的一停） */
            let i = 5;
            let bx = c.bar_item_x(i) + bar_w(c.bar_item(i)) / 2;
            let by = c.bar[1] + BAR_H / 2;
            assert!(c.has_sel() && inside(c.bar, bx, by), "前置条件：这一格在主条上");
            let w0 = c.width;
            assert!(c.wheel_at(bx, by, 1, false), "主条上滚轮必须改线宽");
            assert_eq!(c.width, w0 + 1, "主条上滚一格 = 线宽 +1");
            let (msg, _) = c.notice.clone().expect("改线宽必须给反馈");
            let cap = capsule_of(&c, &msg);
            for r in c.notice_avoid() {
                assert!(!overlap4(cap, r), "胶囊 {cap:?} 压住了 UI {r:?}（主条上滚）");
            }
            assert!(
                cap[0] >= 0 && cap[1] >= 0 && cap[0] + cap[2] <= c.w && cap[1] + cap[3] <= c.h,
                "胶囊 {cap:?} 跑出画布 {}x{}",
                c.w,
                c.h
            );

            /* ② 二级条第一格（笔尖预览）—— owner 截图里鼠标停的就是这条 */
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            let tip = c.sub_rect(SubKind::Tip).expect("马赛克必有笔尖预览格");
            let (sx, sy) = (tip[0] + tip[2] / 2, tip[1] + tip[3] / 2);
            assert!(inside(c.subbar, sx, sy), "前置条件：这一格在二级条上");
            assert!(c.subbar_hit(sx, sy).is_some(), "前置条件：命中的是二级条某一格");
            let (w1, s1) = (c.width, c.strength);
            assert!(c.wheel_at(sx, sy, 1, false), "二级条上的滚轮必须改线宽");
            assert_eq!(c.width, w1 + 1, "二级条上滚一格 = 线宽 +1");
            assert_eq!(c.strength, s1, "改线宽不许碰强度");
            let (msg, _) = c.notice.clone().expect("改线宽必须给反馈");
            let cap = capsule_of(&c, &msg);
            for r in c.notice_avoid() {
                assert!(!overlap4(cap, r), "胶囊 {cap:?} 压住了 UI {r:?}（二级条上滚）");
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑧ 只有这五种情况才吞滚轮（其余一律改线宽）。
    ///
    /// 列表就是 owner/产品给的边界：有模态语义的浮层与"本身写着字"的卡片。
    /// 任何一条被漏掉，就是"滚一下不知道改了什么"；任何一条被多列，
    /// 又会从别的格子上重现"卡住"。
    #[test]
    fn wheel_swallowed_only_by_controls_and_floats() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            let (px, py) = (200, 200);
            let snap = |c: &Ctx| (c.width, c.strength, c.text_sel);

            /* ① 文字输入框开着：整条滚轮让路（用一个非 0 句柄代指，`wheel_at` 只判 != 0） */
            c.editor = 0x1234;
            let s0 = snap(&c);
            assert!(!c.wheel_at(px, py, 1, false), "输入框开着时滚轮不许改线宽");
            assert_eq!(snap(&c), s0, "输入框开着时任何可滚值都不许变");
            c.editor = 0;

            /* ② 提示卡 */
            c.hint = [120, 160, 200, 40];
            let s0 = snap(&c);
            assert!(!c.wheel_at(200, 180, 1, false), "提示卡上滚轮必须被吃掉");
            assert_eq!(snap(&c), s0, "提示卡上串台了");
            c.hint = [0; 4];

            /* ③ 快捷键卡 */
            c.keys = [120, 620, 300, 160];
            let s0 = snap(&c);
            assert!(!c.wheel_at(200, 700, 1, false), "快捷键卡上滚轮必须被吃掉");
            assert_eq!(snap(&c), s0, "快捷键卡上串台了");
            c.keys = [0; 4];

            /* ④-a 复制菜单展开：落点在里面 = 吃掉；落在外面仍然改线宽 */
            c.menu_open = true;
            c.menu = [200, 560, 220, 160];
            let s0 = snap(&c);
            assert!(!c.wheel_at(240, 600, 1, false), "菜单上滚轮必须被吃掉");
            assert_eq!(snap(&c), s0, "菜单上串台了");
            let w0 = c.width;
            assert!(
                c.wheel_at(px, py, 1, false),
                "菜单开着但光标在选区里时仍要改线宽（否则又变成卡住）"
            );
            assert_eq!(c.width, w0 + 1);
            c.menu_open = false;

            /* ④-b 字体下拉展开 */
            c.drop = Some(DropKind::Font);
            c.drop_rect = [200, 560, 180, 200];
            let s0 = snap(&c);
            assert!(!c.wheel_at(240, 600, 1, false), "下拉上滚轮必须被吃掉");
            assert_eq!(snap(&c), s0, "下拉上串台了");
            c.drop = None;

            /* ④-c 二级面板展开 */
            c.sub_open = Some(0);
            c.sub = [200, 560, 240, 140];
            let s0 = snap(&c);
            assert!(!c.wheel_at(240, 600, 1, false), "二级面板上滚轮必须被吃掉");
            assert_eq!(snap(&c), s0, "二级面板上串台了");
            c.sub_open = None;

            /* ⑤ 两个"真的会消费滚轮"的控件保持原语义：改自己、不串线宽 */
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            let sl = c.sub_rect(SubKind::Slider).expect("马赛克必有强度滑块");
            let (x, y) = (sl[0] + sl[2] / 2, sl[1] + sl[3] / 2);
            let (w0, st0) = (c.width, c.strength);
            assert!(c.wheel_at(x, y, 1, false), "滑块上滚轮必须改强度");
            assert_eq!(c.strength, (st0 + 1).min(10));
            assert_eq!(c.width, w0, "改强度不许串到线宽");
            c.tool = Tool::Text;
            c.subbar_layout();
            let fs = c.sub_rect(SubKind::FontSize).expect("文字必有字号框");
            let (x, y) = (fs[0] + fs[2] / 2, fs[1] + fs[3] / 2);
            let (w0, t0) = (c.width, c.text_sel);
            assert!(c.wheel_at(x, y, 1, false), "字号框上滚轮必须改档位");
            assert_eq!(c.text_sel, (t0 + 1).min(TEXT_SIZES.len() - 1));
            assert_eq!(c.width, w0, "改字号不许串到线宽");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑨ 胶囊落点：四种真实摆放各算一次，**都不许压住 UI、都不许出屏**。
    ///
    /// 四个 case 就是主条/二级条会出现的四种几何（朝下、翻到选区上方、菜单展开、
    /// 下拉展开），也是 owner 截到"胶囊盖住二级条"的那一类现场。
    #[test]
    fn bubble_layout_never_covers_ui() {
        let (w, h) = (1400, 900);
        let (tw, th) = (110, 28);
        let cases: [(&str, i32, i32, [[i32; 4]; 3]); 4] = [
            (
                "主条+二级条朝下（光标停在二级条上）",
                700,
                570,
                [[600, 500, 330, 48], [600, 556, 370, 40], [0; 4]],
            ),
            (
                "主条翻到选区上方（光标停在二级条上）",
                700,
                70,
                [[600, 100, 330, 48], [600, 56, 370, 40], [0; 4]],
            ),
            (
                "复制菜单展开（光标停在主条上）",
                700,
                520,
                [[600, 500, 330, 48], [700, 556, 220, 160], [0; 4]],
            ),
            (
                "字体下拉展开（光标停在二级条上）",
                700,
                560,
                [[600, 500, 330, 48], [600, 556, 370, 40], [640, 604, 180, 240]],
            ),
        ];
        for (name, mx, my, raw) in cases {
            let avoid: Vec<[i32; 4]> = raw.iter().copied().filter(|r| r[2] > 0).collect();
            let r = bubble_layout(mx, my, tw, th, w, h, &avoid);
            for a in &avoid {
                assert!(!overlap4(r, *a), "{name}：胶囊 {r:?} 压住了 UI {a:?}");
            }
            assert!(
                r[0] >= 0 && r[1] >= 0 && r[0] + r[2] <= w && r[1] + r[3] <= h,
                "{name}：胶囊 {r:?} 跑出画布 {w}x{h}"
            );
            /* 也不许盖住光标本身（用户正盯着那里） */
            assert!(!inside(r, mx, my), "{name}：胶囊压住了光标");
        }
    }

    /// ⑫ 「更多」格 + 扩展面板：格子命中、面板几何、**8 行逐行**命中 →
    /// 工具行走 `pick_tool`、命令行走自己的动作、面板进 `over_ui` / `wheel_at` 判据、胶囊不压面板。
    ///
    /// **0.6.12 起面板里是「7 个工具 + 1 个命令」**（owner ③ 把 `Tool::Line` 撤了、
    /// ⑤ 把「长截图」放进来）。所以这条用例不再逐个断言"点第 i 行 → 工具变成第 i 个工具"：
    /// 那是"面板只有工具"时代的口径。现在按 `MoreItem` 的两种类型分别断言 ——
    /// 但**命中**那一层不变：第 8 行必须照样命中 `Some(7)`（漏了就是"画了 8 行只命中 7 行"）。
    #[test]
    fn more_cell_and_panel_reach_all_items() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();

            /* ① 第 16 格是「更多」，命中与 tooltip 都要有 */
            let mi = (0..c.bar_len())
                .find(|i| matches!(c.bar_item(*i), BarKind::Act("more")))
                .expect("主条末尾必须有「更多」格");
            assert_eq!(mi, c.bar_len() - 1, "「更多」必须是最后一格");
            let mx = c.bar_item_x(mi) + bar_w(c.bar_item(mi)) / 2;
            let my = c.bar[1] + BAR_H / 2;
            assert_eq!(c.bar_hit(mx, my), Some(mi), "「更多」格中心没命中自己");
            let (label, key) = bar_label(c.bar_item(mi));
            assert_eq!(label, "更多工具", "「更多」的 tooltip 文案缺失");
            assert!(!key.is_empty(), "「更多」的 tooltip 没写面板里有什么");
            /* 它**不是**复制格的右段（那一格的"一格两用"不适用于它） */
            assert!(!c.copy_more_hit(mx, my), "「更多」格不该被当成复制格右段");

            /* ② 面板几何：开起来必须真的长出来，右对齐「更多」格、整块夹进画布 */
            c.tool = Tool::Select;
            c.subbar_layout();
            c.more_open = true;
            c.more_layout();
            assert!(c.more[2] > 0 && c.more[3] > 0, "面板矩形没算出来");
            let want_h = PANEL_PAD * 2 + MORE_ITEMS.len() as i32 * PANEL_ITEM_H;
            assert_eq!(c.more[3], want_h, "面板高度 = 内距 + 8 行");
            assert!(c.more[0] >= 0 && c.more[1] >= 0 && c.more[0] + c.more[2] <= c.w && c.more[1] + c.more[3] <= c.h,
                "面板出画布了：{:?}", c.more);
            let cell_right = c.bar_item_x(mi) + bar_w(c.bar_item(mi));
            assert!(
                (c.more[0] + c.more[2] - cell_right).abs() <= 4,
                "面板要右对齐「更多」格（面板右缘 {} vs 格右缘 {}）",
                c.more[0] + c.more[2],
                cell_right
            );
            /* 面板开的时候二级条也在（Select 也有二级条吗？没有 —— 但色板工具下会叠，
               这里用马赛克复核一次"锚点避开二级条"） */
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            c.more_layout();
            assert!(
                !overlap4(c.more, c.subbar) || c.subbar[2] == 0,
                "面板压住了二级条（锚点没下沉）：panel {:?} vs subbar {:?}",
                c.more,
                c.subbar
            );

            /* ③ 面板在 `over_ui` 里：指针要是箭头（不许掉成绘图十字） */
            let px = c.more[0] + c.more[2] / 2;
            let py = c.more[1] + c.more[3] / 2;
            assert!(inside(c.more, px, py), "前置条件：中心在面板内");
            assert!(c.over_ui(px, py), "面板必须算 UI（放大镜/指针都靠它）");
            assert_eq!(
                c.cursor_kind_at(px, py),
                CursorKind::Arrow,
                "面板上指针必须是箭头"
            );

            /* ④ 滚轮压在面板上必须被吃掉（不许穿透改线宽），面板外照常 */
            let w0 = c.width;
            assert!(!c.wheel_at(px, py, 1, false), "面板上滚轮必须被吃掉");
            assert_eq!(c.width, w0, "面板上滚轮串台了");
            c.more_open = false;
            c.more_layout();
            assert!(c.wheel_at(px, py, 1, false), "面板关掉后同一位置照常改线宽");
            c.width = w0;

            /* ⑤ 8 行逐行命中 → `more_apply` 生效、面板收起。
               owner ③ 起面板里混了两类行：`Tool(_)` 切工具、`LongShot` 进长截图模式，
               所以断言按行类型分开 —— "点第 i 行必须切到第 i 个工具"这句话
               对最后一格已经不成立了。 */
            c.more_open = true;
            c.more_layout();
            for (i, want) in MORE_ITEMS.iter().enumerate() {
                let iy = c.more[1] + PANEL_PAD + i as i32 * PANEL_ITEM_H + PANEL_ITEM_H / 2;
                let ix = c.more[0] + 22;
                assert_eq!(c.more_hit(ix, iy), Some(i), "第 {i} 行（{want:?}）没命中");
                /* 行缝上不命中（内距被调用方"吃掉"，这里只验它不是别的行） */
                assert_ne!(c.more_hit(ix, c.more[1] + PANEL_PAD - 1), Some(i));
                match want {
                    MoreItem::Tool(t) => {
                        c.more_apply(i);
                        assert_eq!(c.tool, *t, "点第 {i} 行没切到 {t:?}");
                        assert!(!c.more_open, "选完工具面板必须收起");
                    }
                    MoreItem::LongShot => {
                        /* 长截图**不是工具**，但它会主动把工具切回 `Select`：
                           进模式之后唯一该做的动作是"滚 + 拖上下边"，留着画笔/文字
                           只会让用户以为自己画上去的东西会进长图（而它不会）。
                           所以这里断言的是"工具被切回 Select"，不是"工具没变"。 */
                        c.more_apply(i);
                        assert_eq!(
                            c.tool,
                            Tool::Select,
                            "进长截图模式必须把工具切回 Select（否则画标注会误导用户）"
                        );
                        assert!(c.long_on, "点「长截图」必须进入长截图模式");
                        assert!(
                            c.long_shot.is_some(),
                            "进模式时必须以当前选区为第一帧（否则第一帧就丢了）"
                        );
                        assert!(!c.more_open, "点了面板里的行，面板必须收起");
                        /* 复位，后面的行接着验 */
                        c.long_on = false;
                        c.long_shot = None;
                        c.long_rect = [0; 4];
                    }
                }
                c.more_open = true;
                c.more_layout();
            }
            /* **命令行也必须命中第 8 行**：面板是"画 8 行"，命中就必须是 8 行 ——
               owner ③ 把 `Tool::Line` 换成「长截图」之后，这一格最容易变成
               "画了但点不到"（布局与命中不同源的老毛病）。 */
            assert_eq!(
                MORE_ITEMS
                    .iter()
                    .filter(|i| matches!(i, MoreItem::LongShot))
                    .count(),
                1,
                "面板里必须正好有一个「长截图」命令行"
            );
            assert_eq!(
                c.more_hit(
                    c.more[0] + 22,
                    c.more[1] + PANEL_PAD + 7 * PANEL_ITEM_H + 2
                ),
                Some(7),
                "命令行（第 8 行）的 more_hit 必须是 Some(7)"
            );
            /* 行下标越界安全：8 行之外没有第 9 行 */
            assert_eq!(
                c.more_hit(c.more[0] + 22, c.more[1] + PANEL_PAD + 8 * PANEL_ITEM_H + 2),
                None
            );

            /* ⑥ 胶囊不压面板：面板开着时滚一下（面板外），弹出的胶囊要避开 `more` */
            c.more_open = true;
            c.more_layout();
            c.width = 3;
            assert!(c.wheel_at(200, 200, 1, false), "画布上滚轮照常改线宽");
            let (msg, _) = c.notice.clone().expect("改线宽必须弹胶囊");
            let cap = capsule_of(&c, &msg);
            for r in c.notice_avoid() {
                assert!(!overlap4(cap, r), "胶囊 {cap:?} 压住了 UI {r:?}（含「更多」面板）");
            }
            assert!(
                c.notice_avoid().iter().any(|r| *r == c.more),
                "面板开着时 `notice_avoid` 必须把它算进去"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }


    /// ⑨-b 胶囊不会"卡住"：`tick()` 到点必须把 `notice` 与 `notice_at` **一起**清掉。
    ///
    /// owner 说的"卡住"有两层：滚轮没反应（已在 ⑦ 修掉），和**胶囊一直挂在屏幕上**。
    /// 后者靠的是"无鼠标事件也会跑"的那条循环：`show_notice_near` → `SetTimer(1, 20)`
    /// → `WM_TIMER` → `tick()`（见 `wnd_proc` 的 `WM_TIMER` 分支，它**不依赖任何
    /// 鼠标消息**）。离屏测试等不了 900ms，所以把 TTL 设成 0 调 `tick()`
    /// —— 判的是"到点清的是不是同一对字段"，计时器本身在真机上验。
    #[test]
    fn notice_capsule_expires_without_mouse_events() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.width = 5;
            assert!(c.wheel_at(200, 200, 1, false), "前置条件：滚一下要弹胶囊");
            assert!(c.notice.is_some() && c.notice_at.is_some(), "改线宽必须落在光标旁");
            assert!(!c.tick(), "900ms 还没到就不该清");
            assert!(c.notice.is_some() && c.notice_at.is_some());
            c.notice_ttl = 0; /* 等价于"已经超时"，不用真睡 900ms */
            assert!(c.tick(), "到点必须要求重绘一次（否则残影留在屏上）");
            assert!(c.notice.is_none(), "到点后文案必须清掉");
            assert!(
                c.notice_at.is_none(),
                "到点后落点也必须清 —— 只清文案会让下一次胶囊出现在老位置"
            );
            assert_eq!(c.notice_ttl, NOTICE_MS, "TTL 要复位成默认值");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑩ 输入框几何：贴右 / 贴底 / 贴右下都不许出画布，宽高随字号变。
    ///
    /// 老代码 x/y 直接取点击点、宽固定 460 —— 点在屏幕右侧或底部时框整体出界，
    /// 用户看不到框（owner：「看不到在哪里输入」的另一半）。
    #[test]
    fn text_edit_rect_stays_on_canvas() {
        let (cw, ch) = (1400, 900);
        let cases = [
            ("常规", 400, 300),
            ("贴右边", cw - 5, 300),
            ("贴底边", 400, ch - 5),
            ("贴右下角", cw - 3, ch - 3),
            ("左上角外（负数点）", -20, -20),
        ];
        for (name, x, y) in cases {
            for sel in 0..TEXT_SIZES.len() {
                let px = text_px(sel);
                let r = text_edit_rect(x, y, px, cw, ch);
                assert!(
                    r[0] >= 0 && r[1] >= 0 && r[0] + r[2] <= cw && r[1] + r[3] <= ch,
                    "{name}（字号档 {sel}）：框 {r:?} 出画布 {cw}x{ch}"
                );
                assert!(r[2] >= 40 && r[3] >= 20, "{name}：框被压得太小 {r:?}");
            }
        }
        /* 宽高要跟着字号走（而不是老版那个死数 460） */
        let small = text_edit_rect(300, 300, text_px(0), cw, ch);
        let big = text_edit_rect(300, 300, text_px(TEXT_SIZES.len() - 1), cw, ch);
        assert!(big[2] > small[2], "大字号必须更宽：{big:?} vs {small:?}");
        assert!(big[3] > small[3], "大字号必须更高：{big:?} vs {small:?}");
        assert_ne!(small[2], 460, "宽度不许再写死 460");
    }

    /// ⑪ 输入框底色：白/浅色标注色必须把底翻到另一侧（否则白字压白卡 = 看不见）。
    #[test]
    fn edit_fill_keeps_the_text_readable() {
        let light = Palette::light();
        let dark = Palette::dark();
        /* 浅色主题 + 白色画笔 → 底必须翻成深色 */
        let f = edit_fill(0xFFFFFF, light);
        assert_eq!(f, Palette::dark().bg, "白字压浅色面板必须翻成深底");
        assert!(
            contrast_ratio(0xFFFFFF, f) > 3.0,
            "翻过之后白色仍看不清（对比度 {}）",
            contrast_ratio(0xFFFFFF, f)
        );
        /* 浅色主题 + 深色画笔 → 底跟着主题（浅） */
        assert_eq!(edit_fill(0x1A1A18, light), light.bg, "深色画笔用主题浅底");
        /* 深色主题 + 白色画笔 → 也用主题底（本来就是深底） */
        assert_eq!(edit_fill(0xFFFFFF, dark), dark.bg, "深色主题下白字直接用主题底");
        /* 深色主题 + 黑色画笔 → 翻成浅底 */
        assert_eq!(edit_fill(0x000000, dark), Palette::light().bg, "黑字压深底必须翻成浅底");
        /* 默认标注色（红色）在两个主题下都得留在主题底上 */
        for pal in [light, dark] {
            let f = edit_fill(0xF5222D, pal);
            assert!(
                contrast_ratio(0xF5222D, f) >= 2.0,
                "默认红色压在 {f:06X} 上看不清"
            );
        }
    }

    /// ⑬ 输入框开着时按 Esc：**只销毁输入框，会话不许被取消**（E2E 用例 16 的真机 bug）。
    ///
    /// 真机现场：输入框（顶层 `WS_POPUP` EDIT）开着时按 Esc，整个截图会话被取消 ——
    /// 覆盖层、输入框、已画标注全部消失。根因是 Esc 落到覆盖层的 `WM_KEYDOWN`
    /// 直落 `done = cancel()`：焦点判断拦不住"自动化把键消息直接投给覆盖层窗口"
    /// 与"EDIT 没拿到焦点"这两条路。根治是把判据改成**只认状态**（`editor != 0`），
    /// 两个 Esc 落点（`WM_KEYDOWN` 的 0x1B 分支、消息循环的键状态轮询）共用
    /// `esc_closes_editor` 这一份处置 —— 本测试钉的就是这份处置的语义。
    #[test]
    fn esc_with_editor_open_closes_only_the_editor() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.tool = Tool::Text;

            /* ① 输入框开着（离屏测试没有真窗口，句柄用非 0 假值代指；
               `DestroyWindow` 对无效句柄只会返回 0，无害）。
               **走 `_with(false)`**（"键已抬起 / 自动化直接投消息"这条路）：
               生产包装 `esc_closes_editor()` 会去读真实键盘状态，单测不许依赖它
               —— "键还按着"那半条路由 `esc_close_waits_for_the_key_release` 覆盖。 */
            c.editor = 0x1234;
            c.editing = Some((200, 200));
            assert!(
                c.esc_closes_editor_with(false),
                "输入框开着时 Esc 必须被输入框消费（返回 true）"
            );
            assert_eq!(c.editor, 0, "输入框必须被销毁");
            assert!(c.editing.is_none(), "编辑锚点必须一起清掉");
            assert!(c.close_pending.is_none(), "键已抬起时不该留待收标记");
            assert!(
                c.done.is_none(),
                "会话不许被取消 —— 用户只是想收输入框（老 bug 就是死在这里）"
            );

            /* ② 输入框已经没了：Esc 必须交回会话语义（不吞），再按一次才退出 */
            assert!(
                !c.esc_closes_editor_with(false),
                "输入框没了之后 Esc 必须交回会话（返回 false）"
            );
            assert!(c.done.is_none(), "这一下仍不该置 cancel（由调用方走原分支）");

            /* ③ 输入框开着时，取消会话的其它入口不受影响：点别处照常提交（commit 路径） */
            c.editor = 0x1234;
            c.editing = Some((200, 200));
            c.commit_text();
            assert_eq!(c.editor, 0, "commit 路径照常销毁输入框");
            assert!(c.done.is_none(), "commit 不是取消");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-c 指针逐格映射。
    ///
    /// 一条测试把"未选区 / 选区内 / 八个把手 / 文字 / 三支自定义笔 / 主条"
    /// 全部断言一遍 —— 因为这几个状态用的是**同一条优先级链**，
    /// 拆成七条只会让"改了顺序谁也发现不了"。
    #[test]
    fn cursor_kind_maps_every_state() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();

            /* ① 未选区：十字（owner 原话"截图的时候默认是 +"） */
            c.sel = None;
            c.areas.clear();
            c.tool = Tool::Select;
            c.subbar_layout();
            assert_eq!(
                c.cursor_kind_at(700, 300),
                CursorKind::Cross,
                "还没框选时必须是十字"
            );

            /* ② 正在拖新选区：也必须是十字（这一下永远是"画框"） */
            c.sel = Some([60, 60, 700, 400]);
            c.areas = vec![[60, 60, 700, 400]];
            c.drag = Drag::NewSel;
            assert_eq!(c.cursor_kind_at(400, 300), CursorKind::Cross);
            c.drag = Drag::None;

            /* ③ Select + 已在选区块内：四向箭头（"这里可以拖"） */
            assert_eq!(
                c.cursor_kind_at(400, 300),
                CursorKind::SizeAll,
                "Select 悬停在选区块内必须是四向箭头"
            );

            /* ④ 八个把手各自的方向 */
            let [sx, sy, sw, sh] = c.sel.unwrap();
            let anchors = [
                ((sx, sy), 0usize, CursorKind::SizeNWSE),
                ((sx + sw, sy), 1, CursorKind::SizeNESW),
                ((sx, sy + sh), 2, CursorKind::SizeNESW),
                ((sx + sw, sy + sh), 3, CursorKind::SizeNWSE),
                ((sx + sw / 2, sy), 4, CursorKind::SizeNS),
                ((sx + sw / 2, sy + sh), 5, CursorKind::SizeNS),
                ((sx, sy + sh / 2), 6, CursorKind::SizeWE),
                ((sx + sw, sy + sh / 2), 7, CursorKind::SizeWE),
            ];
            for ((x, y), i, want) in anchors {
                assert_eq!(c.handle_hit(x, y), Some(i), "({x},{y}) 没命中第 {i} 个把手");
                assert_eq!(handle_cursor(i), want, "第 {i} 个把手的方向映射错了");
                assert_eq!(
                    c.cursor_kind_at(x, y),
                    want,
                    "第 {i} 个把手 ({x},{y}) 的指针不对"
                );
            }

            /* ⑤ 文字 = 工字（哪怕已经在选区内，下一步就是打字） */
            c.tool = Tool::Text;
            c.subbar_layout();
            assert_eq!(c.cursor_kind_at(400, 300), CursorKind::IBeam);

            /* ⑥ 三支自定义笔：各不相同、也不是十字 */
            for (t, want) in [
                (Tool::Pen, CursorKind::Pen),
                (Tool::Marker, CursorKind::Marker),
                (Tool::Eraser, CursorKind::Eraser),
            ] {
                c.tool = t;
                c.subbar_layout();
                assert_eq!(c.cursor_kind_at(400, 300), want, "{t:?} 的指针不对");
            }
            assert!(
                CursorKind::Pen != CursorKind::Marker
                    && CursorKind::Marker != CursorKind::Eraser
                    && CursorKind::Pen != CursorKind::Eraser,
                "三支笔必须是三种不同的光标"
            );

            /* ⑦ 其余绘图工具 / 选区块外一律十字 */
            for t in [
                Tool::Rect,
                Tool::Ellipse,
                Tool::Arrow,
                Tool::Line,
                Tool::Mosaic,
                Tool::Blur,
                Tool::Block,
            ] {
                c.tool = t;
                c.subbar_layout();
                assert_eq!(c.cursor_kind_at(400, 300), CursorKind::Cross, "{t:?}");
            }
            c.tool = Tool::Select;
            c.subbar_layout();
            assert_eq!(c.cursor_kind_at(1000, 700), CursorKind::Cross, "选区块外是十字");

            /* ⑧ 面板上一律系统箭头（主条每一格 + 二级条每一格） */
            for i in 0..c.bar_len() {
                let x = c.bar_item_x(i) + bar_w(c.bar_item(i)) / 2;
                let y = c.bar[1] + BAR_H / 2;
                assert_eq!(
                    c.cursor_kind_at(x, y),
                    CursorKind::Arrow,
                    "主条第 {i} 格上不该是绘图指针"
                );
            }
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            let (items, _) = c.subbar_items();
            for (k, r) in &items {
                let (x, y) = (c.subbar[0] + r[0] + r[2] / 2, c.subbar[1] + r[1] + r[3] / 2);
                assert_eq!(c.cursor_kind_at(x, y), CursorKind::Arrow, "二级条 {k:?} 格上该是箭头");
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-e 滚轮 delta → 格 的累加算术。
    ///
    /// 这条钉子对着"滚轮没法用"的**第二个**真因：传统滚轮一格报 120，
    /// 而高分辨率滚轮 / 精密触控板一次只报 15~60。按"每条消息算一步"会让细粒度
    /// 设备一滚就飞，按"凑满 120 才算"又会因为不累加而永远不动。
    #[test]
    fn wheel_ticks_accumulate_sub_notches() {
        /* ① 一格就是一步 */
        assert_eq!(wheel_ticks(0, 120), (1, 0));
        assert_eq!(wheel_ticks(0, -120), (-1, 0));
        assert_eq!(wheel_ticks(0, 240), (2, 0));

        /* ② 细粒度：8 次 15 = 一格；前 7 次都不算步，余量逐次累积 */
        let mut acc = 0;
        let mut steps = 0;
        for i in 0..8 {
            let (t, rest) = wheel_ticks(acc, 15);
            acc = rest;
            steps += t;
            assert_eq!(t, if i == 7 { 1 } else { 0 }, "第 {i} 次 15 不该提前算一步");
        }
        assert_eq!(steps, 1, "8×15 = 120，正好一格");
        assert_eq!(acc, 0, "凑满一格之后余量必须清零");

        /* ③ 反向滚动把余量抵掉，不会"攒够一格突然往回跳" */
        let (t, rest) = wheel_ticks(60, -30);
        assert_eq!((t, rest), (0, 30), "60 - 30 只剩 30，不该算一步也不该变负");

        /* ④ 一次大 delta（快速滚动）连跳多格，余量仍留在 0..120 之间 */
        let (t, rest) = wheel_ticks(0, 600);
        assert_eq!((t, rest), (5, 0));
        let (t, rest) = wheel_ticks(0, 130);
        assert_eq!((t, rest), (1, 10));
        assert!(rest.abs() < 120, "余量必须始终小于一格，否则会吞掉步数");
    }

    /// ⑤-f 自定义光标的掩码形状（`--ignored`，只给肉眼复核用）。
    ///
    /// 光标是**单色 32×32**，装到机器上才看得见形状 —— 这一条把三支笔打成 ASCII，
    /// 出问题时几秒钟就能看出"笔尖热点跑到笔尾去了"。
    /// 跑法：`cargo test --release ... cursor_mask_ascii -- --ignored --nocapture`
    #[test]
    #[ignore = "预览用：打印三支自定义光标的掩码"]
    fn cursor_mask_ascii() {
        for (name, ink, hot) in [
            ("pen", pen_ink as fn(f32, f32) -> Ink, (2.5f32, 29.5f32)),
            ("marker", marker_ink as fn(f32, f32) -> Ink, (2.0, 30.0)),
            ("eraser", eraser_ink as fn(f32, f32) -> Ink, (16.0, 16.0)),
        ] {
            let m = cursor_mask(ink, hot, 32);
            println!("---- {name} (hotspot {:?}) ----", m.hotspot);
            for y in 0..32 {
                let mut row = String::new();
                for x in 0..32 {
                    let o = y as usize * 4 + (x / 8) as usize;
                    let bit = 0x80u8 >> (x % 8);
                    /* AND=1 → 透出屏幕；AND=0 且 XOR=0 → 黑；AND=0 且 XOR=1 → 白 */
                    let clear = m.and[o] & bit != 0;
                    let white = m.xor[o] & bit != 0;
                    row.push(match (clear, white) {
                        (true, _) => ' ',
                        (false, false) => '#',
                        (false, true) => '.',
                    });
                }
                println!("{row}|");
            }
        }
    }

    /// ⑤-g 拖拽进行中：指针**锁定在这次手势上**，全程不再按几何重算。
    ///
    /// QA 二轮抓到的回归（本轮引入）：`on_move` 在 `r[2] > 6 && r[3] > 6` 不满足时
    /// 拒绝写入 `sel`（缩到 7px 下限、或把手被拉过对边），`sel` 冻住而光标继续走 ——
    /// 走出冻结把手的热区后 `handle_hit` 返回 None，指针就从斜箭头掉成四向箭头。
    ///
    /// 这条测试故意让**指针位置与手势方向不一致**（把光标放在块正中央去断言
    /// `Resize(i)` 的方向）：锁的是手势，不是位置。按几何算的话这里是 `SizeAll`。
    #[test]
    fn drag_cursor_is_locked_to_the_gesture() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            let [sx, sy, sw, sh] = c.sel.unwrap();
            let (cx, cy) = (sx + sw / 2, sy + sh / 2); // 块正中央：几何上算不出把手

            /* ① 新框：全程十字。连文字工具都必须是十字 —— 你正在画框，不是打字 */
            c.drag = Drag::NewSel;
            for t in [Tool::Select, Tool::Text, Tool::Pen, Tool::Rect] {
                c.tool = t;
                c.subbar_layout();
                assert_eq!(
                    c.cursor_kind_at(cx, cy),
                    CursorKind::Cross,
                    "{t:?} 拖新框时必须锁成十字"
                );
            }

            /* ② 移动选区 / 拖图片：四向箭头 */
            c.tool = Tool::Select;
            c.subbar_layout();
            c.drag = Drag::MoveSel;
            assert_eq!(c.cursor_kind_at(cx, cy), CursorKind::SizeAll, "MoveSel 要锁四向箭头");
            c.drag = Drag::MoveImg(0);
            assert_eq!(c.cursor_kind_at(cx, cy), CursorKind::SizeAll, "MoveImg 也要锁四向箭头");

            /* ③ 八个把手方向逐一锁死（方向表在这里写死，不从 `handle_cursor` 反向抄） */
            let want = [
                CursorKind::SizeNWSE, // 0 左上
                CursorKind::SizeNESW, // 1 右上
                CursorKind::SizeNESW, // 2 左下
                CursorKind::SizeNWSE, // 3 右下
                CursorKind::SizeNS,   // 4 上中
                CursorKind::SizeNS,   // 5 下中
                CursorKind::SizeWE,   // 6 左中
                CursorKind::SizeWE,   // 7 右中
            ];
            for (i, w) in want.iter().enumerate() {
                c.drag = Drag::Resize(i);
                assert_eq!(
                    c.cursor_kind_at(cx, cy),
                    *w,
                    "Resize({i}) 在块中央也必须锁成手势方向"
                );
            }

            /* ④ 面板优先级仍在手势之上：拖拽中光标扫过主条 → 系统箭头 */
            c.drag = Drag::Resize(3);
            let bx = c.bar_item_x(0) + bar_w(c.bar_item(0)) / 2;
            assert_eq!(
                c.cursor_kind_at(bx, c.bar[1] + BAR_H / 2),
                CursorKind::Arrow,
                "拖着的时候扫到主条，指针也该让给系统箭头"
            );

            /* ⑤ 不拖的时候（`None` / `Draw`）行为不变：按几何算 */
            c.drag = Drag::None;
            assert_eq!(c.cursor_kind_at(cx, cy), CursorKind::SizeAll, "不拖时块中央是四向箭头");
            c.tool = Tool::Pen;
            c.subbar_layout();
            c.drag = Drag::Draw;
            assert_eq!(c.cursor_kind_at(cx, cy), CursorKind::Pen, "画笔拖拽中还是画笔");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-h 复刻真实闪的那一帧：**`sel` 已冻结、光标还在走**。
    ///
    /// 7×7 是"拒绝写入"之后 `sel` 能停住的最小块（门槛是 `> 6`）。
    /// 先证明这个前提下几何已经**算不出把手**（否则这条测试没有区分力），
    /// 再证明锁上手势之后指针纹丝不动 —— 包括光标跑出选区块之外时。
    #[test]
    fn drag_cursor_survives_frozen_selection() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            /* 冻结态：`sel0` 是 40×40，被拖到 7×7 之后 `on_move` 就不再写 `sel` */
            c.sel0 = [100, 100, 40, 40];
            c.sel = Some([100, 100, 7, 7]);
            c.tool = Tool::Select;
            c.subbar_layout();

            /* 前提 A：块中央已经算不出把手（热区半径 t = 2，够不到中心） */
            assert_eq!(c.handle_hit(103, 103), None, "7×7 的块中央不该命中任何把手");
            /* 前提 B：不拖拽时，这几个点的指针**确实不一样** —— 证明本测试有区分力 */
            c.drag = Drag::None;
            assert_eq!(
                c.cursor_kind_at(103, 103),
                CursorKind::SizeAll,
                "不拖时块中央是四向箭头（这正是闪过去的那个值）"
            );
            assert_eq!(
                c.cursor_kind_at(110, 110),
                CursorKind::Cross,
                "不拖时块外是十字（这也是闪过去的那个值）"
            );

            /* ① 冻结后光标继续往块内走 → 必须还是按下时那个斜箭头 */
            c.drag = Drag::Resize(0);
            for (x, y) in [(100, 100), (103, 103), (104, 104), (110, 110), (140, 140)] {
                assert_eq!(
                    c.cursor_kind_at(x, y),
                    CursorKind::SizeNWSE,
                    "sel 冻结后光标走到 ({x},{y}) 指针就变了 —— 拖拽中不许按几何重算"
                );
            }

            /* ② 换一个方向：锁的是"这一下"，不是固定值 */
            c.drag = Drag::Resize(2); // 左下
            assert_eq!(c.cursor_kind_at(103, 103), CursorKind::SizeNESW);
            c.drag = Drag::Resize(5); // 下中
            assert_eq!(c.cursor_kind_at(103, 103), CursorKind::SizeNS);

            /* ③ 光标完全跑出覆盖层（负坐标）也不许改主意 */
            c.drag = Drag::Resize(1); // 右上
            for (x, y) in [(-40, -40), (2000, 2000), (-5, 400)] {
                assert_eq!(
                    c.cursor_kind_at(x, y),
                    CursorKind::SizeNESW,
                    "光标出了覆盖层 ({x},{y}) 指针就变了"
                );
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= QA 独立验收（AM-0006） ================="

       上面那几条是**工程师自己写给自己**的：它们只走「锚点 / 光标恰好落在把手上」
       这些最容易写的点。下面这一组不重复它们，只钉三类它们没覆盖、但出问题最难查的地方：

       ① `handle_hit` 从 4 角扩到 8 个之后，**选区块内部还移动得了吗** ——
          这是本轮最容易引入的回归：热区一宽，"拖块"就变成"拉把手"；
       ② 指针方向 ↔ 实际缩放轴必须同源（"指针是斜箭头、拉出来是纵向"）；
       ③ 光标掩码的行对齐 / 句柄缓存 —— 真机上分别表现为"高 DPI 光标糊成一团"
          和"GDI 句柄泄漏把截图卡死"，离屏 BMP 一律看不出来。

       跑法：`cargo test --release --manifest-path src-tauri/Cargo.toml qa_` */

    /// 把手热区半宽。`handle_hit` 里那个 `T` 是函数内私有 const，改那边要一起改这里；
    /// 故意写死而不是引用，是为了让"有人偷偷把热区调宽"在测试里立刻炸。
    const QA_T: i32 = 6;

    /// 参考实现：**改动前**（HEAD 6c0c1a0）的四角命中，逐字节抄自老代码。
    /// 用它证明"新算法只是在老算法之上补了四边中点"，既没有把老把手抢走、也没有挪位。
    fn qa_legacy_handle_hit(sel: [i32; 4], x: i32, y: i32) -> Option<usize> {
        let [sx, sy, sw, sh] = sel;
        let pts = [(sx, sy), (sx + sw, sy), (sx, sy + sh), (sx + sw, sy + sh)];
        for (i, (cx, cy)) in pts.iter().enumerate() {
            if (x - cx).abs() <= QA_T && (y - cy).abs() <= QA_T {
                return Some(i);
            }
        }
        None
    }

    /// 八个把手的锚点（0..3 四角，4..7 上/下/左/右边中点），顺序与 `handle_hit` 一致。
    fn qa_anchors(sel: [i32; 4]) -> [((i32, i32), usize); 8] {
        let [sx, sy, sw, sh] = sel;
        let (mx, my) = (sx + sw / 2, sy + sh / 2);
        [
            ((sx, sy), 0),
            ((sx + sw, sy), 1),
            ((sx, sy + sh), 2),
            ((sx + sw, sy + sh), 3),
            ((mx, sy), 4),
            ((mx, sy + sh), 5),
            ((sx, my), 6),
            ((sx + sw, my), 7),
        ]
    }

    fn qa_is_sizing(k: CursorKind) -> bool {
        matches!(
            k,
            CursorKind::SizeAll
                | CursorKind::SizeNWSE
                | CursorKind::SizeNESW
                | CursorKind::SizeWE
                | CursorKind::SizeNS
        )
    }

    /// ① 边界：热区深度**恰好**是 T，且角上优先。
    #[test]
    fn qa_handle_hit_boundary_and_corner_priority() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            let [sx, sy, sw, sh] = c.sel.unwrap();
            let (mx, my) = (sx + sw / 2, sy + sh / 2);

            /* 八个锚点各自命中自己（含四边中点） */
            for ((x, y), i) in qa_anchors(c.sel.unwrap()) {
                assert_eq!(c.handle_hit(x, y), Some(i), "锚点 ({x},{y}) 该命中第 {i} 个把手");
            }

            /* 热区深度必须**恰好** T：T 以内命中，T+1 出界。两侧都要验，
               否则"隐形把手"会变成一条半宽 2T 的宽条，把块内部吃掉一大片。 */
            assert_eq!(c.handle_hit(mx, sy + QA_T), Some(4), "上边中点内侧 T 该命中");
            assert_eq!(c.handle_hit(mx, sy + QA_T + 1), None, "上边中点热区深度超过 T");
            assert_eq!(c.handle_hit(mx, sy - QA_T), Some(4), "上边中点外侧 T 以内该命中");
            assert_eq!(c.handle_hit(mx, sy - QA_T - 1), None, "上边中点热区向外溢出了 T");
            assert_eq!(c.handle_hit(sx + QA_T, my), Some(6), "左边中点内侧 T 该命中");
            assert_eq!(c.handle_hit(sx + QA_T + 1, my), None, "左边中点热区深度超过 T");

            /* 角上优先：窄块上「左上角」与「上边中点」的热区必然重叠，必须是角。
               用 24 宽（正好 mx-T == sx+T）：无论 T 是不是按块大小收缩，这两片都相交。 */
            c.sel = Some([100, 100, 24, 120]);
            assert_eq!(c.handle_hit(106, 100), Some(0), "角与边中点重叠时角必须优先");

            /* 块内远离边缘处 = 移动选区（不是把手） */
            c.sel = Some([sx, sy, sw, sh]);
            assert_eq!(c.handle_hit(mx, my), None, "块正中央必须是「移动选区」");
            assert_eq!(c.handle_hit(sx + 30, sy + 30), None, "块内远离边缘处必须是移动");
            /* **owner ④（0.6.12）：整条边都能拉** —— 这一段是老断言的**反转**。
               0.6.11 这里写的是"贴着边、但不在中点 = 仍是移动"（边中点是 13px 小窗），
               那正是 owner 说的「截图框在边框应该也可以拖拉才对，而不是只能在四个角
               拖拉」。现在：垂直距离 ≤ T、且投影落在边的区间内 = 拖那条边。

               四类点位都钉住（team 要求）：**边中点**（上面已验）、**边 1/4 处**、
               **角**（上面已验）、**块中心**（下面已验，必须仍是拖块）。 */
            assert_eq!(c.handle_hit(sx + 3, my - 40), Some(6), "贴左边缘任意处都该拖左边");
            assert_eq!(
                c.handle_hit(sx + QA_T, my - 40),
                Some(6),
                "正好 T 深度、离中点 40px，也是拖左边"
            );
            assert_eq!(c.handle_hit(mx - 40, sy + QA_T), Some(4), "贴上边缘任意处都该拖上边");
            let qx = sx + sw / 4;
            let qy = sy + sh / 4;
            assert_eq!(c.handle_hit(qx, sy), Some(4), "上边 1/4 处");
            assert_eq!(c.handle_hit(qx, sy - QA_T), Some(4), "上边 1/4 处、外侧 T 以内");
            assert_eq!(c.handle_hit(qx, sy + sh), Some(5), "下边 1/4 处");
            assert_eq!(c.handle_hit(sx, qy), Some(6), "左边 1/4 处");
            assert_eq!(c.handle_hit(sx + sw, qy), Some(7), "右边 1/4 处");
            assert_eq!(c.handle_hit(sx + sw + QA_T, qy), Some(7), "右边 1/4 处、外侧 T 以内");
            /* 但**出了 T 就是块内**：整条边只占 T 那一条带，不许往里漫 */
            assert_eq!(
                c.handle_hit(qx, sy + QA_T + 1),
                None,
                "上边 1/4 处往内 T+1 就该是「拖块」"
            );

            /* 块外不命中 */
            assert_eq!(c.handle_hit(sx - 30, sy - 30), None, "块外左上不该命中");
            assert_eq!(c.handle_hit(sx + sw + 30, sy + sh + 30), None, "块外右下不该命中");

            /* 零尺寸选区（正在拖新框的那一帧）不许命中任何把手 */
            c.sel = Some([200, 200, 0, 0]);
            assert_eq!(c.handle_hit(200, 200), None, "零尺寸选区不该命中把手");
            c.sel = Some([200, 200, -10, 8]);
            assert_eq!(c.handle_hit(200, 200), None, "负宽选区不该命中把手");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ② 非回归 + owner ④ 的新口径：**老的四角命中一个都不许动**，
    /// 新增的命中必须全部落在「整条边的 ±T 带」上。
    ///
    /// 这条比"八个锚点命中"强得多：它逐点扫过整个块（含外扩 12px），
    /// 任何"角被边抢走""热区偏了一格""边上留了缝"都会被抓出来。
    ///
    /// 0.6.12 的改动：0.6.11 这里只认"四边中点 ±T"，还额外断言"新增的块内点 < 5%"
    /// （那条编码的正是 owner 要改掉的"只有中点能拉"）。现在整条边都是把手，
    /// 块内一圈必然被吃掉 —— 所以换了一条更强的边界：**吃掉的那一圈宽度必须恰好是 T**，
    /// 且块心那一大片仍然是"拖块"（`qa_tiny_selection_is_not_fully_eaten_by_handles` 兜底）。
    #[test]
    fn qa_handle_hit_is_legacy_superset_plus_full_edges() {
        unsafe {
            let (c, bmp) = wheel_ctx();
            let sel = c.sel.unwrap();
            let [sx, sy, sw, sh] = sel;
            let (mx, my) = (sx + sw / 2, sy + sh / 2);
            let (mut added, mut inside_n, mut added_inside) = (0usize, 0usize, 0usize);

            for y in (sy - 12)..=(sy + sh + 12) {
                for x in (sx - 12)..=(sx + sw + 12) {
                    let old = qa_legacy_handle_hit(sel, x, y);
                    let new = c.handle_hit(x, y);
                    let pin = x > sx && x < sx + sw && y > sy && y < sy + sh;
                    if pin {
                        inside_n += 1;
                    }
                    if let Some(o) = old {
                        assert_eq!(
                            new,
                            Some(o),
                            "({x},{y})：老的四角把手被改动了（老={o:?} 新={new:?}）"
                        );
                        continue;
                    }
                    if let Some(n) = new {
                        assert!(n >= 4, "({x},{y})：新增命中必须来自四条边，实际是第 {n} 个");
                        /* 每条边的判据 = 投影落在区间内 + 垂直距离 ≤ T */
                        let ok = match n {
                            4 => x >= sx && x <= sx + sw && (y - sy).abs() <= QA_T,
                            5 => x >= sx && x <= sx + sw && (y - (sy + sh)).abs() <= QA_T,
                            6 => y >= sy && y <= sy + sh && (x - sx).abs() <= QA_T,
                            _ => y >= sy && y <= sy + sh && (x - (sx + sw)).abs() <= QA_T,
                        };
                        assert!(ok, "({x},{y}) 被判成第 {n} 个把手，但不满足该边热区的几何条件");
                        added += 1;
                        if pin {
                            added_inside += 1;
                        }
                    }
                }
            }

            assert!(added > 0, "四条边一个点都没多判出来 —— 整条边能拖没接上");
            /* 块内被吃掉的必须是**边界那一圈**，不能漫到中间去：
               一圈 T 宽的框内面积 ≈ 2T(w+h)，块内总面积 = (w-1)(h-1)。
               用 40% 当上限：700×400 的块实际约 2×6×1100 / 698×398 ≈ 4.7%。 */
            assert!(
                added_inside * 100 < inside_n * 40,
                "四条边的热区吃掉了 {added_inside}/{inside_n} 个块内点（超过 40%），\
                 块内没地方拖动了"
            );
            /* 块心必须还是"拖块"（owner ④ 要求边能拖，但**不能把整块吃掉**） */
            assert_eq!(c.handle_hit(mx, my), None, "块正中央必须仍是「拖块」");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ③ 极小块：把手热区不许把一整块吃得一个可移动点都不剩。
    ///
    /// 现实可达性：拖框下限是 `r[2] > 3 && r[3] > 3`（`on_mouse` 的 `Drag::NewSel` 分支），
    /// 所以 4×4 以上的块都拿得到；缩放下限是 7×7。热区半宽 T=6，四个角各盖
    /// (2T+1)² 的一片 —— 宽高只要落在十几个像素里（实测 8×8 / 12×12 / 13×13），
    /// 四片就连成一片，块内**一个可移动像素都不剩**：用户按在块中间拖不动。
    #[test]
    fn qa_tiny_selection_is_not_fully_eaten_by_handles() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            let mut report = Vec::new();
            let free_of = |c: &Ctx, w: i32, h: i32| -> (i32, i32) {
                let mut free = 0;
                let mut total = 0;
                for y in 101..(100 + h) {
                    for x in 101..(100 + w) {
                        total += 1;
                        if c.handle_hit(x, y).is_none() {
                            free += 1;
                        }
                    }
                }
                (free, total)
            };

            /* 六档**全部**断言，一个都不许被吃光。12×12 / 13×13 是修复前实测为
               0/121 与 0/144 的两档 —— 只把它们写进 report 而不断言，就等于
               把回归价值丢掉了。 */
            for (w, h) in [(8, 8), (12, 12), (13, 13), (14, 14), (20, 20), (40, 10)] {
                c.sel = Some([100, 100, w, h]);
                let (free, total) = free_of(&*c, w, h);
                report.push(format!("{w}x{h}={free}/{total}"));
                assert!(
                    free > 0,
                    "{w}×{h} 选区内部 0 个可移动点：把手热区把整块吃光，\
                     用户按在块中间拖不动（全部样本：{}）",
                    report.join(" ")
                );
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ---------- ② 指针方向 ↔ 实际缩放轴 必须同源 ---------- */

    /// ④ 每个把手的**实际几何**改动的轴，必须与 `handle_cursor` 给的指针方向一致。
    ///
    /// 这条钉的是本轮最危险的一类错：指针表（`handle_cursor`）与几何表（`resize_sel`）
    /// 是两张 match，写歪一格就是"指针是 ↕ 斜箭头、拉出来却是纵向"，
    /// 静态读代码几乎看不出来，只有真机拖一下才发现。
    #[test]
    fn qa_handle_cursor_axis_matches_resize_axis() {
        let sel0 = [100, 100, 200, 120];
        let (x0, y0, w0, h0) = (sel0[0], sel0[1], sel0[2], sel0[3]);
        let (x1, y1) = (x0 + w0, y0 + h0);
        for ((ax, ay), i) in qa_anchors(sel0) {
            /* 统一往右下拖 (+13,+7)：两个轴的位移都非零、且不会被 7px 下限截断 */
            let cur = (ax + 13, ay + 7);
            let r = resize_sel(sel0, i, (ax, ay), cur);
            let k = handle_cursor(i);
            let (want_x, want_y) = match k {
                CursorKind::SizeWE => (true, false),
                CursorKind::SizeNS => (false, true),
                CursorKind::SizeNWSE | CursorKind::SizeNESW => (true, true),
                other => panic!("第 {i} 个把手映射到了非缩放指针 {other:?}"),
            };
            let (got_x, got_y) = (r[0] != x0 || r[2] != w0, r[1] != y0 || r[3] != h0);
            assert_eq!(
                (got_x, got_y),
                (want_x, want_y),
                "第 {i} 个把手（指针 {k:?}）实际改动的轴不一致：sel0={sel0:?} → {r:?}"
            );

            /* 方向符号：右侧把手往右拖该变宽、左侧变窄；下侧变高、上侧变矮 */
            if want_x {
                if ax == x1 {
                    assert!(r[2] > w0, "第 {i} 个（右侧）往右拖，宽度该变大：{r:?}");
                } else {
                    assert!(r[2] < w0, "第 {i} 个（左侧）往右拖，宽度该变小：{r:?}");
                }
            }
            if want_y {
                if ay == y1 {
                    assert!(r[3] > h0, "第 {i} 个（下侧）往下拖，高度该变大：{r:?}");
                } else {
                    assert!(r[3] < h0, "第 {i} 个（上侧）往下拖，高度该变小：{r:?}");
                }
            }
            /* 对侧那条边必须**钉死**：拉左边不许顺手把右边也挪了 */
            if ax == x0 {
                assert_eq!(r[0] + r[2], x1, "第 {i} 个拉左边时，右边没有钉住：{r:?}");
            }
            if ax == x1 {
                assert_eq!(r[0], x0, "第 {i} 个拉右边时，左边没有钉住：{r:?}");
            }
            if ay == y0 {
                assert_eq!(r[1] + r[3], y1, "第 {i} 个拉上边时，下边没有钉住：{r:?}");
            }
            if ay == y1 {
                assert_eq!(r[1], y0, "第 {i} 个拉下边时，上边没有钉住：{r:?}");
            }
        }
    }

    /// ⑤ `resize_sel` 对 0..=3 必须与**改动前**两份内联 match 逐像素一致。
    ///
    /// 本轮把 `on_mouse` / `on_move` 里各一份 match 收成 `resize_sel` 一份
    /// （这是好事 —— 预览与落库不会再分叉）。风险在于"收的时候抄错一格"，
    /// 而那种错只在拖动过程中出现，落库结果看着又是对的。这里用老代码原样重算比对。
    #[test]
    fn qa_resize_sel_matches_legacy_corner_geometry() {
        let sel0 = [100, 100, 200, 120];
        let (x1, y1) = (sel0[0] + sel0[2], sel0[1] + sel0[3]);
        let cases = [
            ((100, 100), (140, 150)),
            ((300, 100), (250, 160)),
            ((100, 220), (130, 300)),
            ((300, 220), (310, 260)),
            ((300, 100), (120, 140)),
            ((100, 220), (330, 90)),
        ];
        for ((ax, ay), (x, y)) in cases {
            for i in 0..4usize {
                /* 老实现（HEAD 6c0c1a0，`on_move` 里那份），原样照抄 */
                let mut want = sel0;
                match i {
                    0 => {
                        want[0] = sel0[0] + (x - ax);
                        want[1] = sel0[1] + (y - ay);
                        want[2] = x1 - want[0];
                        want[3] = y1 - want[1];
                    }
                    1 => {
                        want[1] = sel0[1] + (y - ay);
                        want[2] = x - sel0[0];
                        want[3] = y1 - want[1];
                    }
                    2 => {
                        want[0] = sel0[0] + (x - ax);
                        want[2] = x1 - want[0];
                        want[3] = y - sel0[1];
                    }
                    _ => {
                        want[2] = x - sel0[0];
                        want[3] = y - sel0[1];
                    }
                }
                assert_eq!(
                    resize_sel(sel0, i, (ax, ay), (x, y)),
                    want,
                    "第 {i} 个把手 anchor=({ax},{ay}) cur=({x},{y}) 与老几何不一致"
                );
            }
        }
    }

    /// ⑥ 指针说"要干什么"，点下去就**必须**是那件事。
    ///
    /// `cursor_kind_at` 是本轮新引入的"唯一真相"（注释原话：文字工具 → 工字，
    /// "哪怕已经在选区内，用户下一步就是打字"）。那么按下鼠标时就不能被选区把手截走。
    /// 但 `on_mouse` 里 `handle_hit` 那一段是**无工具条件**的（line 6756），
    /// 于是四边中点热区一加，文字/铅笔/矩形等工具在选区边缘中点上一点 = 缩放选区。
    #[test]
    fn qa_pointer_and_click_must_agree_on_every_tool() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            let sel = c.sel.unwrap();
            let mid_edges: Vec<(i32, i32)> = qa_anchors(sel)
                .into_iter()
                .filter(|(_, i)| *i >= 4)
                .map(|(p, _)| p)
                .collect();

            /* Select：指针是缩放箭头，点击也确实进 Resize —— 一致 */
            c.tool = Tool::Select;
            c.subbar_layout();
            for &(x, y) in &mid_edges {
                assert!(c.handle_hit(x, y).is_some(), "Select 下 ({x},{y}) 该命中把手");
                assert!(
                    qa_is_sizing(c.cursor_kind_at(x, y)),
                    "Select 下 ({x},{y}) 该是缩放指针"
                );
            }

            /* 其它工具：指针是十字 / 工字 / 笔，点击就**不许**变成缩放 */
            let others = [
                Tool::Text,
                Tool::Pen,
                Tool::Marker,
                Tool::Eraser,
                Tool::Rect,
                Tool::Ellipse,
                Tool::Line,
                Tool::Arrow,
                Tool::Mosaic,
                Tool::Blur,
                Tool::Block,
                Tool::Number,
                Tool::Sticker,
                Tool::Check,
                Tool::Cross,
                Tool::Callout,
                Tool::Image,
            ];
            let mut offenders: Vec<String> = Vec::new();
            for t in others {
                c.tool = t;
                c.subbar_layout();
                for &(x, y) in &mid_edges {
                    let k = c.cursor_kind_at(x, y);
                    assert!(
                        !qa_is_sizing(k),
                        "{t:?} 在 ({x},{y}) 上报了缩放指针 {k:?}，与 handle_hit 的分派矛盾"
                    );
                    if c.handle_hit(x, y).is_some() {
                        offenders.push(format!("{t:?}@({x},{y})→指针{k:?}"));
                    }
                }
            }
            assert!(
                offenders.is_empty(),
                "指针说\"要画/要打字\"，点下去却变成缩放选区（{} 处）：{}",
                offenders.len(),
                offenders.join(" ")
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ---------- ③ 滚轮：余量、三路不串 ---------- */

    /// ⑦ `wheel_ticks` 的余量守恒：任何前缀上 |余量| < 120，且一格都不许丢。
    #[test]
    fn qa_wheel_ticks_conserve_every_notch() {
        let seqs: Vec<Vec<i32>> = vec![
            vec![15; 8],
            vec![-15; 8],
            vec![15; 7],
            vec![120, 120, -120],
            vec![600],
            vec![15, 120, -30, 45, -200],
            vec![0, 0, 0],
            vec![-1; 119],
            vec![-1; 120],
            vec![60, -120, -60],
        ];
        for seq in seqs {
            let mut acc = 0;
            let mut ticks = 0;
            for &d in &seq {
                let (t, rest) = wheel_ticks(acc, d);
                ticks += t;
                acc = rest;
                assert!(
                    acc.abs() < 120,
                    "余量越界（{}）：seq={seq:?} acc={acc} —— 攒着的余量超过一格会吞掉步数",
                    acc
                );
            }
            let total: i32 = seq.iter().sum();
            assert_eq!(
                ticks * 120 + acc,
                total,
                "余量被丢掉了：seq={seq:?} 折出 {ticks} 格 + 余 {acc} ≠ 原始 {total}"
            );
        }
        /* 8 次 15 必须**正好**一格（不能 0 也不能 2） */
        let (mut acc, mut n) = (0, 0);
        for _ in 0..8 {
            let (t, r) = wheel_ticks(acc, 15);
            acc = r;
            n += t;
        }
        assert_eq!((n, acc), (1, 0), "8×15=120 必须正好折成一格且余量为 0");
    }

    /// ⑫ 两个函数**接缝**上的一致性：`wheel_ticks` 折出几格，`wheel_at` 就必须走几步。
    ///
    /// 第一轮这里是断的：`wheel_ticks(0, 600)` 老老实实折出 5 格，`wheel_at` 却只取符号
    /// → 一次 600 的消息只走 1 步（快速滚动"滚很快但很慢"）。两个函数各自都对，
    /// 接缝上丢信息 —— 只有把两条串起来断言才抓得到，所以这条单独存在。
    #[test]
    fn qa_wheel_tick_magnitude_reaches_the_field() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();

            /* ① 画布（无选区）：600 → 5 格 → 线宽 +5 */
            c.sel = None;
            c.areas.clear();
            c.tool = Tool::Select;
            c.subbar_layout();
            assert!(!c.over_ui(700, 300));
            let (ticks, rest) = wheel_ticks(0, 600);
            assert_eq!((ticks, rest), (5, 0), "600 该折成 5 格");
            let before = c.width;
            assert!(c.wheel_at(700, 300, ticks, false));
            assert_eq!(c.width, before + 5, "一次 600 的消息必须走 5 步，不是 1 步");

            /* ② 反向：-240 → -2 格 → 线宽 -2 */
            let (ticks, _) = wheel_ticks(0, -240);
            assert_eq!(ticks, -2);
            let before = c.width;
            assert!(c.wheel_at(700, 300, ticks, false));
            assert_eq!(c.width, before - 2, "反向滚动也要按格数走");

            /* ③ 二级条滑块上同样按格数走：ticks=2 → 强度 +2。
               注意 `subbar_layout` 只在**有选区**时产出几何（它就是挂在选区下面的），
               所以这里要把 sel 放回去，否则 `subbar_hit` 恒为 None，点会漏到线宽那条路上。 */
            c.sel = Some([60, 60, 700, 400]);
            c.areas = vec![[60, 60, 700, 400]];
            c.tool = Tool::Mosaic;
            c.subbar_layout();
            let sl = c.sub_rect(SubKind::Slider).expect("马赛克必须有强度滑块");
            let (x, y) = (sl[0] + sl[2] / 2, sl[1] + sl[3] / 2);
            c.strength = 3;
            assert!(c.wheel_at(x, y, 2, false));
            assert_eq!(c.strength, 5, "ticks=2 该走 2 档强度");

            /* ④ 幅度再大也不许越过夹逼：ticks=999 → 停在 W_MAX，且不再算"消费" */
            c.sel = Some([60, 60, 700, 400]);
            c.areas = vec![[60, 60, 700, 400]];
            c.tool = Tool::Select;
            c.subbar_layout();
            c.width = W_MAX - 2;
            assert!(c.wheel_at(200, 200, 999, false));
            assert_eq!(c.width, W_MAX, "大幅滚动必须停在 W_MAX");
            assert!(!c.wheel_at(200, 200, 999, false), "到顶后不该再算消费");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑧ 滚轮压在**提示卡 / 快捷键面板**上时必须被吃掉 —— 这两块也是 `over_ui` 的成员，
    /// 但工程师只测了主条和二级条。漏掉的后果是"想滚提示卡，线宽偷偷变了"。
    #[test]
    fn qa_wheel_over_floating_panels_never_touches_width() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.sel = None;
            c.areas.clear();
            c.tool = Tool::Select;
            c.subbar_layout();
            assert!(!c.over_ui(700, 300), "前置条件：(700,300) 不该算 UI");

            /* 无选区：滚轮照常改线宽，但**不弹提示**（提示位要让给首屏引导卡） */
            let w0 = c.width;
            assert!(c.wheel_at(700, 300, 1, false), "画布上滚轮必须改线宽");
            assert_eq!(c.width, w0 + 1, "一格 = 1px，且不许被别的分支截胡");
            assert!(
                c.notice.is_none(),
                "没有选区时不该弹「线宽 N」——它会把首屏引导卡顶掉"
            );

            /* 提示卡上：吃掉，一个字段都不碰 */
            c.hint = [600, 280, 200, 40];
            let (w1, s1, t1) = (c.width, c.strength, c.text_sel);
            assert!(!c.wheel_at(650, 300, 1, false), "提示卡上滚轮必须被吃掉");
            assert_eq!((c.width, c.strength, c.text_sel), (w1, s1, t1), "提示卡上串台了");

            /* 快捷键面板上：同样吃掉 */
            c.hint = [0; 4];
            c.keys = [100, 700, 300, 160];
            let (w2, s2, t2) = (c.width, c.strength, c.text_sel);
            assert!(!c.wheel_at(200, 760, 1, false), "快捷键面板上滚轮必须被吃掉");
            assert_eq!((c.width, c.strength, c.text_sel), (w2, s2, t2), "快捷键面板上串台了");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ---------- ④ 光标掩码：行对齐 / 句柄缓存 / 真建得出来 ---------- */

    /// ⑨ 1bpp 掩码的每一行必须按 **WORD 对齐**，且有效位之外必须是"透明"。
    ///
    /// 32 宽正好 4 字节，所以平时看不出问题；一旦系统光标尺寸是 48 / 非 16 的倍数，
    /// 行不补齐就会整张图斜着错位（`CreateCursor` 只认这个版式）。
    #[test]
    fn qa_cursor_mask_rows_are_word_aligned() {
        for size in [8, 16, 20, 32, 33, 40, 48, 64] {
            for (name, ink, hot) in [
                ("pen", pen_ink as fn(f32, f32) -> Ink, (2.5f32, 29.5f32)),
                ("marker", marker_ink as fn(f32, f32) -> Ink, (2.0f32, 30.0f32)),
                ("eraser", eraser_ink as fn(f32, f32) -> Ink, (16.0f32, 16.0f32)),
            ] {
                let m = cursor_mask(ink, hot, size);
                let stride = ((size as usize + 15) / 16) * 2;
                assert_eq!(stride % 2, 0, "size={size} 行字节数 {stride} 不是 WORD 的整数倍");
                assert_eq!(m.size, size, "{name} size 被改写了");
                assert_eq!(
                    m.and.len(),
                    stride * size as usize,
                    "{name} size={size} AND 平面长度 {}/应为 {} —— 行没补齐",
                    m.and.len(),
                    stride * size as usize
                );
                assert_eq!(m.xor.len(), m.and.len(), "{name} size={size} XOR 平面长度不齐");
                /* 最后一列必须落在本行之内，否则就写到下一行去了（"斜着错位"的真因） */
                assert!(
                    (size as usize - 1) / 8 < stride,
                    "{name} size={size}: 最后一列的字节下标 {} 越过了 stride {stride}",
                    (size as usize - 1) / 8
                );
                /* 有效位之外必须 AND=1（透出屏幕）/ XOR=0，否则光标右侧会拖一排垃圾 */
                for py in 0..size {
                    let row = py as usize * stride;
                    for px in (size as usize)..(stride * 8) {
                        let o = row + px / 8;
                        let bit = 0x80u8 >> (px % 8);
                        assert_eq!(
                            m.and[o] & bit,
                            bit,
                            "{name} size={size} 第 {py} 行第 {px} 位 AND 不是透明（应恒为 1）"
                        );
                        assert_eq!(
                            m.xor[o] & bit,
                            0,
                            "{name} size={size} 第 {py} 行第 {px} 位 XOR 不是 0"
                        );
                    }
                }
                /* 热点必须在光标矩形内 */
                assert!(
                    (0..size).contains(&m.hotspot.0) && (0..size).contains(&m.hotspot.1),
                    "{name} size={size} 热点 {:?} 跑到光标外面了",
                    m.hotspot
                );
            }
        }
    }

    /// ⑩ `cursor_handle` 只在**首次**创建，之后必然命中缓存（GDI 句柄泄漏的防线）。
    ///
    /// 做法：先取一次拿到真句柄；再把槽位换成哨兵，若还走 `CreateCursor` 就绝不会
    /// 返回哨兵 —— 于是"这一帧又建了一个"会被当场抓住。
    #[test]
    fn qa_cursor_handle_is_built_once_then_cached() {
        use std::sync::atomic::Ordering;
        for kind in [
            CursorKind::Pen,
            CursorKind::Marker,
            CursorKind::Eraser,
            CursorKind::Cross,
            CursorKind::SizeNWSE,
        ] {
            let first = cursor_handle(kind);
            assert_ne!(first, 0, "{kind:?} 取不到句柄（SetCursor(0) 会把指针弄没）");
            assert_eq!(
                CUR_HANDLES[kind.idx()].load(Ordering::SeqCst),
                first,
                "{kind:?} 的句柄没进 `CUR_HANDLES` —— 每次移动都会新建一个 GDI 句柄"
            );
            for _ in 0..200 {
                assert_eq!(cursor_handle(kind), first, "{kind:?} 同一支光标取到了两个句柄");
            }

            /* 哨兵：证明"非首次"那条路根本不碰 `CreateCursor` */
            const SENTINEL: isize = 0x5EED_5EED;
            let old = CUR_HANDLES[kind.idx()].swap(SENTINEL, Ordering::SeqCst);
            assert_eq!(old, first);
            for _ in 0..200 {
                assert_eq!(
                    cursor_handle(kind),
                    SENTINEL,
                    "{kind:?} 命中了缓存却没直接返回 —— 仍在每帧 CreateCursor"
                );
            }
            CUR_HANDLES[kind.idx()].store(old, Ordering::SeqCst);
        }
    }

    #[link(name = "user32")]
    extern "system" {
        fn DestroyCursor(h: isize) -> i32;
    }

    /// ⑪ `CreateCursor` 真的吃得下我们生成的这套掩码（32 与系统尺寸两档都试）。
    ///
    /// 上面几条只验"数组算得对"；这一条把它**真交给 GDI**。
    /// `CreateCursor` 失败时 `build_custom_cursor` 会静默退回箭头，界面上完全看不出，
    /// 只有"为什么铅笔工具没有小笔"这种模糊反馈 —— 所以必须在这里断言。
    #[test]
    fn qa_create_cursor_accepts_our_masks() {
        unsafe {
            let mut sizes = vec![32, 48];
            let sys = GetSystemMetrics(SM_CXCURSOR);
            if sys >= 8 {
                sizes.push(sys);
            }
            sizes.dedup();
            for size in sizes {
                for (name, ink, hot) in [
                    ("pen", pen_ink as fn(f32, f32) -> Ink, (2.5f32, 29.5f32)),
                    ("marker", marker_ink as fn(f32, f32) -> Ink, (2.0f32, 30.0f32)),
                    ("eraser", eraser_ink as fn(f32, f32) -> Ink, (16.0f32, 16.0f32)),
                ] {
                    let m = cursor_mask(ink, hot, size);
                    let h = CreateCursor(
                        GetModuleHandleW(std::ptr::null()),
                        m.hotspot.0,
                        m.hotspot.1,
                        m.size,
                        m.size,
                        m.and.as_ptr(),
                        m.xor.as_ptr(),
                    );
                    assert_ne!(
                        h, 0,
                        "CreateCursor 拒绝了 {name} 的掩码（size={size}, hot={:?}）\
                         —— 行对齐 / 平面版式不对，真机上会静默退回系统箭头",
                        m.hotspot
                    );
                    assert_ne!(DestroyCursor(h), 0, "{name} size={size} 的光标句柄释放失败");
                }
            }
        }
    }

    /* ---------- ⑤ 必修 1 的四个边界场景（lead 指定复验） ---------- */

    /// 探针：用**行为**反推某个块当前生效的热区半宽 `t`。
    ///
    /// 做法是问"上边中点往下第 d 像素还算不算第 4 个把手"——`t` 就是还能命中的最大 d。
    /// 不读那个私有局部变量，所以它验的是**实际生效的**半径，实现怎么改写都逃不掉。
    fn qa_probe_t(c: &Ctx, sel: [i32; 4]) -> i32 {
        let (mx, sy) = (sel[0] + sel[2] / 2, sel[1]);
        let mut t = -1;
        for d in 0..=24 {
            match c.handle_hit(mx, sy + d) {
                Some(4) => t = d,
                _ if d > 0 => break,
                _ => {}
            }
        }
        t
    }

    /// ⑬ 门禁必须覆盖**八个**把手、**所有**非 Select 工具。
    ///
    /// 第一轮我只验了四个边中点（60 处），四个角是更早留下的老洞；门禁一加就该一起覆盖，
    /// 否则下一轮有人把条件从"整函数"挪成"只判边中点"，角上的指针说谎就回来了。
    ///
    /// 结构依据：`c.drag = Drag::Resize(i)` 全仓**只有一个**赋值点（`on_mouse` 6800，
    /// 就在这个门禁后面）。所以"非 Select 工具 → `handle_hit` 恒 `None`"
    /// 等价于"非 Select 工具永远进不了 Resize"，不必真跑消息循环。
    #[test]
    fn qa_resize_gate_covers_all_eight_handles() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            let anchors = qa_anchors(c.sel.unwrap());
            let non_select = [
                Tool::Text,
                Tool::Pen,
                Tool::Marker,
                Tool::Eraser,
                Tool::Rect,
                Tool::Ellipse,
                Tool::Line,
                Tool::Arrow,
                Tool::Mosaic,
                Tool::Blur,
                Tool::Block,
                Tool::Number,
                Tool::Sticker,
                Tool::Check,
                Tool::Cross,
                Tool::Callout,
                Tool::Image,
            ];
            let mut bad = Vec::new();
            for t in non_select {
                c.tool = t;
                c.subbar_layout();
                for ((x, y), _i) in anchors {
                    if let Some(j) = c.handle_hit(x, y) {
                        bad.push(format!("{t:?}@({x},{y})→第{j}"));
                    }
                }
            }
            assert!(
                bad.is_empty(),
                "非 Select 工具仍被把手截走（{} 处）：{}",
                bad.len(),
                bad.join(" ")
            );

            /* 反过来：Select 下八个把手一个不许少（门禁不能把正经用法一起关掉） */
            c.tool = Tool::Select;
            c.subbar_layout();
            for ((x, y), i) in anchors {
                assert_eq!(c.handle_hit(x, y), Some(i), "Select 下 ({x},{y}) 丢了第 {i} 个把手");
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑭ 门禁只看工具、**不看拖拽状态** —— 所以一次拖拽里它不会"中途关掉"。
    ///
    /// lead 担心的"拖到一半把手消失"要两件事同时成立才会发生：
    /// ① `on_move` / `on_up` 中途重新去问 `handle_hit`（它们读的是 `Drag::Resize(i)`
    ///    里存下来的 `i`，不问）；
    /// ② `handle_hit` 的结果依赖 `drag`（下面这条就是钉它）。
    /// 两条都不成立 ⇒ 拖拽不可能被门禁打断。
    #[test]
    fn qa_handle_gate_is_drag_independent() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.tool = Tool::Select;
            c.subbar_layout();
            let anchors = qa_anchors(c.sel.unwrap());
            let base: Vec<Option<usize>> = anchors
                .iter()
                .map(|((x, y), _)| c.handle_hit(*x, *y))
                .collect();

            let drags = [
                Drag::None,
                Drag::NewSel,
                Drag::MoveSel,
                Drag::Draw,
                Drag::MoveImg(0),
                Drag::Resize(0),
                Drag::Resize(3),
                Drag::Resize(7),
            ];
            for (n, d) in drags.into_iter().enumerate() {
                c.drag = d;
                let now: Vec<Option<usize>> = anchors
                    .iter()
                    .map(|((x, y), _)| c.handle_hit(*x, *y))
                    .collect();
                assert_eq!(
                    now, base,
                    "第 {n} 种拖拽状态改变了把手命中集 —— 门禁会在拖拽中途关掉"
                );
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑮ 下拉 / 菜单 / 二级面板 / 文字编辑器开着时，把手命中语义**一个字不变**。
    ///
    /// lead 点的两条具体场景：
    /// · **下拉展开时点画布** → `on_mouse` 6749-6755 先收菜单，然后走同一条分派；
    ///   非 Select 工具 `handle_hit` 为 `None` → 落到"画一笔"，不会变成缩放。
    /// · **文字编辑器开着压边中点** → `on_mouse` 6581 先 `commit_text()`，`tool` 仍是
    ///   `Text`，`handle_hit` 仍为 `None` → 落到 `start_text()`（打字），不会变成缩放。
    ///   改之前这里会先提交文字、再顺手把选区缩一下，用户很难把两件事分开归因。
    #[test]
    fn qa_dispatch_state_does_not_change_handle_semantics() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            let anchors = qa_anchors(c.sel.unwrap());
            let mid = anchors[4].0;

            for tool in [Tool::Select, Tool::Text, Tool::Pen, Tool::Rect] {
                c.tool = tool;
                c.subbar_layout();
                let want: Vec<Option<usize>> = anchors
                    .iter()
                    .map(|((x, y), _)| c.handle_hit(*x, *y))
                    .collect();

                for (name, setup, clear) in [
                    ("菜单展开", 0u8, 0u8),
                    ("下拉展开", 1, 1),
                    ("二级面板展开", 2, 2),
                    ("文字编辑器开启", 3, 3),
                ] {
                    match setup {
                        0 => c.menu_open = true,
                        1 => c.drop = Some(DropKind::Font),
                        2 => c.sub_open = Some(0),
                        _ => c.editor = 1,
                    }
                    let got: Vec<Option<usize>> = anchors
                        .iter()
                        .map(|((x, y), _)| c.handle_hit(*x, *y))
                        .collect();
                    assert_eq!(got, want, "{tool:?} 在「{name}」时把手命中集变了");
                    match clear {
                        0 => c.menu_open = false,
                        1 => c.drop = None,
                        2 => c.sub_open = None,
                        _ => c.editor = 0,
                    }
                }

                /* 文字工具：边中点必须是 None，否则按下去是缩放而不是打字 */
                if tool == Tool::Text {
                    assert_eq!(
                        c.handle_hit(mid.0, mid.1),
                        None,
                        "文字工具压边中点必须返回 None（才能落到 start_text）"
                    );
                }
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑯ 热区半宽表：**常用尺寸必须还是 6**，小块按 `sw/4` 收，下限 2。
    ///
    /// lead 的具体担心："700×400 这种常用尺寸热区是否仍是 6" —— 如果实现被改成
    /// 统一按块缩放，大块的把手会变得极难点中（贴着边反而拉不到，比不加把手更糟）。
    /// 这条用行为探针把 6 / 6 / 5 / 3 / 3 / 3 / 2 逐个钉死。
    #[test]
    fn qa_handle_radius_table() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.tool = Tool::Select;
            c.subbar_layout();
            for ((w, h), want) in [
                ((700, 400), 6), // 常用尺寸：手感一个字不许变
                ((24, 120), 6),  // sw/4 == 6，正好还没开始缩
                ((20, 20), 5),
                ((14, 14), 3),
                ((13, 13), 3),
                ((12, 12), 3),
                ((8, 8), 2), // max(2) 下限
            ] {
                c.sel = Some([100, 100, w, h]);
                let got = qa_probe_t(&c, [100, 100, w, h]);
                assert_eq!(got, want, "{w}×{h} 的热区半宽是 {got}，应为 {want}");
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }
}

#[cfg(test)]
mod stack_tests {
    /*! 多框选纵向拼接的像素单测（0.4.24）。

        为什么要它：拼接只发生在"复制/保存/贴图"那一刻，真机手测要装包、框三块、
        再粘出来量尺寸。这里直接喂一块假屏幕缓冲，把"高度=各块之和""窄块右侧补透明"
        "排序按上→下"三件事钉住，改像素循环时立刻能发现。 */

    use super::stack_blocks;
    use super::StackDir;

    /// 假屏幕：B = x*10、G = y*10、R = 200，方便断言取到的是哪一行哪一列
    fn buf(w: i32, h: i32) -> Vec<u8> {
        let mut v = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                v[o] = (x * 10) as u8;
                v[o + 1] = (y * 10) as u8;
                v[o + 2] = 200;
                v[o + 3] = 255;
            }
        }
        v
    }

    #[test]
    fn stacks_vertically_without_gap() {
        let src = buf(4, 6);
        /* 故意**倒着**传：下面那块先给，上面那块后给 —— 排序必须自己按 y 排 */
        let (out, w, h) =
            stack_blocks(&src, 4, 6, &[[2, 4, 2, 2], [0, 0, 4, 2]], StackDir::Vertical).unwrap();
        assert_eq!((w, h), (4, 4), "宽度取最宽块，高度 = 各块之和（空隙不留）");

        /* 第一行是上面那块（源 0,0）：B=0 G=0 R=200 → RGBA [200,0,0,255] */
        assert_eq!(&out[0..4], &[200, 0, 0, 255]);

        /* 第三行（y=2）是下面那块的第一行，左对齐；源 (2,4) → B=20 G=40 R=200 */
        let o = (2 * 4) * 4;
        assert_eq!(&out[o..o + 4], &[200, 40, 20, 255], "窄块左对齐贴到左边");

        /* 窄块只有 2 列，右边两列补全透明 */
        let o = (2 * 4 + 3) * 4;
        assert_eq!(&out[o..o + 4], &[0, 0, 0, 0], "窄块右侧补透明");
    }

    #[test]
    fn empty_input_is_none() {
        let src = buf(4, 4);
        assert!(stack_blocks(&src, 4, 4, &[], StackDir::Vertical).is_none());
        assert!(stack_blocks(&src, 4, 4, &[[0, 0, 0, 5]], StackDir::Vertical).is_none());
        assert!(stack_blocks(&src, 4, 4, &[], StackDir::Horizontal).is_none());
        assert!(stack_blocks(&src, 4, 4, &[[0, 0, 5, 0]], StackDir::Horizontal).is_none());
    }

    /* ---------- ⑥ 横向拼接（owner：「用 tab 来控制是纵向拼一张，还是横向拼一张」） ---------- */

    /// 两块横拼：宽 = 各块之和、高 = 最高那块；顺序 = 左 → 右（**不看传入顺序**）。
    #[test]
    fn stacks_horizontally_left_to_right() {
        let src = buf(8, 4);
        /* 故意把右边那块先传：排序必须自己按 x 排 */
        let (out, w, h) =
            stack_blocks(&src, 8, 4, &[[5, 0, 3, 2], [0, 0, 2, 2]], StackDir::Horizontal).unwrap();
        assert_eq!((w, h), (5, 2), "宽度 = 各块之和，高度取最高块");

        /* 第一列是左边那块（源 0,0）：B=0 → RGBA [200,0,0,255] */
        assert_eq!(&out[0..4], &[200, 0, 0, 255]);
        /* 第 2 列起是右边那块（源 5,0）：B=50 G=0 R=200 */
        let o = 2 * 4;
        assert_eq!(&out[o..o + 4], &[200, 0, 50, 255], "右边那块紧贴左边那块，间距 0");
    }

    /// 三块横拼 / 纵拼：总尺寸都等于各块之和（① 尺寸 = 各块之和 这条硬要求）。
    #[test]
    fn three_blocks_sum_up_in_both_directions() {
        let src = buf(12, 12);
        let rs = [[0, 0, 3, 4], [5, 0, 2, 6], [9, 0, 1, 2]];
        let (_, w, h) = stack_blocks(&src, 12, 12, &rs, StackDir::Vertical).unwrap();
        assert_eq!((w, h), (3, 12), "纵拼：宽取最宽块，高 = 4+6+2");
        let (_, w, h) = stack_blocks(&src, 12, 12, &rs, StackDir::Horizontal).unwrap();
        assert_eq!((w, h), (6, 6), "横拼：宽 = 3+2+1，高取最高块");
    }

    /// 横拼的阅读顺序：同一列里按 y 排（左→右优先，再上→下）。
    #[test]
    fn horizontal_order_is_x_then_y() {
        let src = buf(10, 10);
        let (out, w, _h) = stack_blocks(
            &src,
            10,
            10,
            &[[6, 0, 2, 2], [0, 4, 2, 2], [0, 0, 2, 2]],
            StackDir::Horizontal,
        )
        .unwrap();
        assert_eq!(w, 6);
        /* 第一列来自 (0,0)：G=0；第二列来自 (0,4)：G=40；第三列来自 (6,0)：G=0 */
        assert_eq!(&out[0..4], &[200, 0, 0, 255], "先放 x 最小的 (0,0)");
        let o = 2 * 4;
        assert_eq!(&out[o..o + 4], &[200, 40, 0, 255], "同 x 时按 y：接着是 (0,4)");
    }
}

#[cfg(test)]
mod pick_tests {
    /*! 取色器 / 窗口识别的纯逻辑单测（0.5.x）。

        为什么只测这几块：真窗口、真光标、真 DPI 在 CI/沙箱里都没有，
        `WindowFromPoint` / `DwmGetWindowAttribute` 只能装机手测。
        但"面板会不会出屏""窗口矩形夹不夹得住""色值格式对不对"全是纯算术，
        改一个边界条件就能在这里立刻发现。 */

    use super::*;

    /// 面板默认在光标右下；靠右/靠下时翻到左/上，且始终完整留在屏幕里。
    #[test]
    fn loupe_flips_and_stays_on_screen() {
        let (pw, ph) = (loupe_panel_w(), loupe_panel_h());
        let (sw, sh) = (1920, 1080);

        /* 右下角：必须翻到左上方 */
        let r = loupe_at(1900, 1000, sw, sh);
        assert_eq!((r[2], r[3]), (pw, ph));
        assert!(r[0] + pw <= sw, "贴右边时面板出屏：{r:?}");
        assert!(r[1] + ph <= sh, "贴下边时面板出屏：{r:?}");
        assert!(r[0] < 1900, "贴右边应该翻到光标左侧：{r:?}");
        assert!(r[1] < 1000, "贴下边应该翻到光标上方：{r:?}");

        /* 四角 + 中心：一个都不许出屏 */
        for (cx, cy) in [
            (0, 0),
            (sw - 1, 0),
            (0, sh - 1),
            (sw - 1, sh - 1),
            (sw / 2, sh / 2),
        ] {
            let r = loupe_at(cx, cy, sw, sh);
            assert!(
                r[0] >= 0 && r[1] >= 0 && r[0] + pw <= sw && r[1] + ph <= sh,
                "光标 ({cx},{cy}) 处面板出屏：{r:?}"
            );
        }
    }

    /// 屏幕比面板还小（极端窗口/远程桌面）：不能 panic，也不能返回负数。
    #[test]
    fn loupe_survives_tiny_screen() {
        let r = loupe_at(10, 10, 120, 90);
        assert!(r[0] >= 0 && r[1] >= 0, "小屏夹紧不应出现负坐标：{r:?}");
    }

    /// 窗口矩形要 clamp 到虚拟桌面：DWM 最大化窗口的边框常见负坐标。
    #[test]
    fn window_rect_clamps_to_desktop() {
        assert_eq!(clamp_rect([-10, -10, 100, 100], 1920, 1080), Some([0, 0, 90, 90]));
        assert_eq!(
            clamp_rect([1900, 1070, 100, 100], 1920, 1080),
            Some([1900, 1070, 20, 10])
        );
        /* 整块在屏幕外 / 零尺寸：没有可截的东西 */
        assert_eq!(clamp_rect([2000, 2000, 50, 50], 1920, 1080), None);
        assert_eq!(clamp_rect([10, 10, 0, 50], 1920, 1080), None);
    }

    /// 色值格式：默认 `R, G, B`，Shift 后 `#RRGGBB`；0 / 255 两个边界都要对。
    #[test]
    fn formats_rgb_and_hex_at_bounds() {
        assert_eq!(fmt_rgb(0, 0, 0), "0, 0, 0");
        assert_eq!(fmt_rgb(255, 255, 255), "255, 255, 255");
        assert_eq!(fmt_rgb(250, 250, 248), "250, 250, 248");

        assert_eq!(fmt_hex(0, 0, 0), "#000000");
        assert_eq!(fmt_hex(255, 255, 255), "#FFFFFF");
        /* 单个数字必须补零：10 / 171 / 255 → 0A AB FF */
        assert_eq!(fmt_hex(10, 171, 255), "#0AABFF");
    }
}

#[cfg(test)]
mod menu_tests {
    /*! `[复制|▾]` 下拉的**行几何**（AM-0003）。

        为什么这几条必须是单测而不是"人工点一遍"：菜单从 3 行涨到 5 个位置，
        而"能画不能点 / 点中错行"是这张坑表里反复出现的形态（#49/#50）。
        覆盖层是 GDI 直绘、没有 DOM，自动化点不了（坑 #51），所以把**几何**抽成纯函数，
        让"老 3 行一个像素都没动"这件事由断言钉死，人只负责看外观与手感。

        两条硬断言（T02 完成判据 ②；AM-0004 起 owner 批准改写其中 3 条，见下方标注）：
        1. 前 3 行的 y 偏移等于**改动前的绝对值** 5 / 38 / 71（绝对值硬编码，见下条注释）；
        2. AM-0003 时代判的是 action 集合 `{copy, saveas, peek}`；AM-0004 起 owner
           批准顺手把第 2 行那处 `Ctrl+S` 误标改对（`save` 落到新行「保存到截图库」、
           `saveas` 换成 `Ctrl+Shift+S`），菜单涨到 4 行 —— 相关断言已按
           design-snip-visual.md §5.1 / §5.5 重写（授权记录见 ready.md §3.0.2）。 */

    use super::*;

    /// 前 3 行的 y 偏移必须还是 **5 / 38 / 71** —— 这是**从改动前的代码里读出来的绝对值**，
    /// 不是"把实现里那条表达式再抄一遍"。
    ///
    /// 为什么强调这件事：这个测试原来写的是 `menu_item_dy(i) == 5 + i * (MENU_ITEM_H + MENU_GAP)`，
    /// 而实现就是同一个表达式 —— 它**恒真**，无论怎么改实现都过，等于没有测试。
    /// 基准必须是"外部事实"（旧版本里画在哪儿），否则测的只是"代码等于它自己"。
    ///
    /// 这 3 个数值的来源：`fde8b36`（本变更之前的最后一次提交）里 `draw_menu` 的旧公式
    /// `iy = y + 5 + i * (32 + 1)`，i = 0/1/2 ⇒ 5 / 38 / 71（`MENU_ITEM_H = 32`、`MENU_GAP = 1`）。
    #[test]
    fn first_three_rows_keep_the_old_offsets() {
        /* 硬编码绝对值：实现改坏（比如把 MENU_ITEM_H 改成 30、或把 gap 并进行高）这里立刻红。 */
        const OLD_Y: [i32; 3] = [5, 38, 71];
        for (i, want) in OLD_Y.iter().enumerate() {
            assert_eq!(
                menu_item_dy(i),
                *want,
                "第 {i} 行的 y 偏移必须仍是改动前的绝对值 {want}"
            );
        }
        /* 绘制用 `menu_item_dy(i)`（`draw_menu` 里 `y + menu_item_dy(i)`），
           命中用 `menu_row_at(click_y - menu.y)`。两条路都拿这 3 个绝对值点一次：
           保证"画在 5/38/71 的三行"就是"点 5/38/71 命中的三行"。 */
        for (i, want) in OLD_Y.iter().enumerate() {
            assert_eq!(
                menu_row_at(*want),
                Some(i),
                "绝对值 {want} 必须命中第 {i} 行（画在哪就要能点到哪）"
            );
        }
    }

    /* ---------------- 以下 3 条：AM-0004 授权改写的既有判据 ----------------

       为什么要改：owner 2026-12-01 指令 4 要求把「另存为 PNG」的键帽改成 `Ctrl+Shift+S`
       并补一行「保存到截图库　`Ctrl+S`」。上一轮（AM-0003）为了守住"老 3 行不变"，
       把「`len()==3`」「第 2 行是 `Ctrl+S`」「sep=104 / tail=113 / total=150」写成了硬断言 ——
       需求一变，这三条**必然**红。这不是"改到绿"，是**判据跟着需求一起改**，
       授权记录见 `docs/architecture/design-snip-visual.md` §5.1 / §5.5 与 `ready.md` §3.0.2。

       **新期望值不是试出来的**（设计 §5.4 的公式，输入 = 需求给的行数 n=4 +
       改动前就存在的 5 个常量），QA 可以不看实现独立复算：
           row(i) = 5 + i*(32+1)     → 5, 38, 71, 104
           sep    = 5 + n*(32+1)     = 137
           tail   = sep + 9          = 146
           total  = tail + 32 + 5    = 183       （等价：10 + n*32 + n*1 + 9 + 32 = 183）
           tail_ix= n + 1            = 5
       本文件里 5 / 32 / 9 / 5(底部内距) / 上内距 10 都是**改动前就有的常量**，
       只有 n=4 来自需求。 */

    /// **键帽 ↔ 动作**的双向对照表（AC-04 ③ / AC-18 ⑤）。
    ///
    /// **必须字面写死 4 对，不许从 `MENU_ITEMS` 生成** —— 从菜单生成就是"自己等于自己"，
    /// 菜单里写错键帽它也照样绿。正确性靠这里人工核对 `WM_KEYDOWN` 的分支行号：
    ///   · `("{Ctrl+C}", "copy")`   ←→ `0x43 if ctrl => deliver_to(c, "copy")`
    ///   · `("Ctrl+S", "save")`     ←→ `0x53 if ctrl => deliver_to(c, "save")`
    ///   · `("Ctrl+Shift+S","saveas")` ←→ `0x53 if ctrl && shift => deliver_to(c, "saveas")`
    ///   · `("Ctrl+P", "peek")`     ←→ `0x50 if ctrl => deliver_to(c, "peek")`
    /// （坑 #46 的双向要求：菜单写的键必须有人接，代码接的键菜单必须写。）
    const KEYMAP: [(&str, &str); 4] = [
        ("Ctrl+C", "copy"),
        ("Ctrl+S", "save"),
        ("Ctrl+Shift+S", "saveas"),
        ("Ctrl+P", "peek"),
    ];

    /// 原名 `old_rows_keep_their_text_keys_and_actions`（"老 3 行逐字不变"）——
    /// 需求变了，改名 + 改内容：现在判"4 行的文案/键帽/动作都对，且每行的键帽真有代码接"。
    #[test]
    fn menu_rows_text_keys_match_real_keys() {
        assert_eq!(MENU_ITEMS.len(), 4, "AM-0004 起是 4 个动作行");
        /* ① 四行**逐字**（文案 / 键帽 / 动作 / 图标） */
        assert_eq!(MENU_ITEMS[0], ("复制到剪贴板", "Ctrl+C", "copy", "copy"));
        assert_eq!(MENU_ITEMS[1], ("保存到截图库", "Ctrl+S", "save", "save"));
        assert_eq!(MENU_ITEMS[2], ("另存为 PNG", "Ctrl+Shift+S", "saveas", "saveas"));
        assert_eq!(MENU_ITEMS[3], ("贴到桌面", "Ctrl+P", "peek", "pin"));
        /* ② action 集合 */
        let acts: Vec<&str> = MENU_ITEMS.iter().map(|m| m.2).collect();
        assert_eq!(acts, vec!["copy", "save", "saveas", "peek"]);
        /* ③ 键帽 ↔ 动作：**双向**都对才算过 */
        for (key, action) in KEYMAP {
            let hits = MENU_ITEMS
                .iter()
                .filter(|m| m.1 == key && m.2 == action)
                .count();
            assert_eq!(
                hits, 1,
                "KEYMAP 里的 ({key}, {action}) 在 MENU_ITEMS 里应恰好出现 1 次，实际 {hits} 次"
            );
        }
        for m in MENU_ITEMS {
            assert!(
                KEYMAP.iter().any(|(k, a)| *k == m.1 && *a == m.2),
                "菜单行「{}」的键帽 {} / 动作 {} 在 KEYMAP 里没有对应的 WM_KEYDOWN 分支",
                m.0,
                m.1,
                m.2
            );
        }
    }

    #[test]
    fn tail_row_and_separator_geometry() {
        /* 尾部三字段**逐字保留**（AM-0003 立的判据，几何变了但它不变） */
        assert_eq!(MENU_TAIL.len(), 1, "只加一条去向：加到灵感板");
        assert_eq!(MENU_TAIL[0].0, "加到灵感板");
        assert_eq!(MENU_TAIL[0].1, "Ctrl+B", "键帽必须与 WM_KEYDOWN 的分支成对（坑 #46）");
        assert_eq!(MENU_TAIL[0].2, ACTION_TO_BOARD);
        assert_eq!(ACTION_TO_BOARD, "board", "与 main.rs 的 match 模式同源");
        /* AM-0004 的新期望值（由 §5.4 的公式推出，见本模块头部注释）：
           n=4 → sep=5+4*33=137、tail=137+9=146、total=146+32+5=183 */
        assert_eq!(menu_sep_dy(), 137, "分隔线：5 + n*(32+1)，n=4");
        assert_eq!(menu_sep_dy() + MENU_SEP_H, menu_tail_dy(), "二级入口贴分隔线底边");
        assert_eq!(menu_tail_dy(), 146);
        assert_eq!(menu_total_h(), 183);
        /* 等价校验：换一条路算一遍，两条必须相等（§5.4 的"等价校验"） */
        assert_eq!(
            10 + MENU_ITEMS.len() as i32 * MENU_ITEM_H
                + MENU_ITEMS.len() as i32 * MENU_GAP
                + MENU_SEP_H
                + MENU_ITEM_H,
            menu_total_h(),
            "total 的两条算法必须相等"
        );
        assert_eq!(menu_tail_dy() + MENU_ITEM_H + 5, menu_total_h(), "底部 5px 内距");
        /* 历史值保留为注释：3 行时代的面板高是 10 + 3*32 + 2*1 = 108（不含分隔线与尾部）。
           现在把公式写成"随行数变"，3 行代入仍是 108 —— 但**不再断言 108**
           （它已经不是当前的行数）。 */
        let n3 = 3i32;
        assert_eq!(10 + n3 * MENU_ITEM_H + (n3 - 1) * MENU_GAP, 108, "3 行时代的面板高");
    }

    #[test]
    fn row_hit_matches_drawn_geometry() {
        /* 所有动作行：顶部到底部前 1px 都命中自己（AM-0004：`0..3` → `0..MENU_ITEMS.len()`） */
        for i in 0..MENU_ITEMS.len() {
            let y0 = menu_item_dy(i);
            assert_eq!(menu_row_at(y0), Some(i), "第 {i} 行顶部应命中它自己");
            assert_eq!(menu_row_at(y0 + MENU_ITEM_H - 1), Some(i));
            /* 行末之后那 1px 缝不命中（点缝隙不该触发任何交付）—— **逐字保留** */
            assert_eq!(menu_row_at(y0 + MENU_ITEM_H), None, "行间缝隙不该命中");
        }
        /* 分隔线整块不命中（它只是视觉分隔）—— **逐字保留** */
        assert_eq!(menu_row_at(menu_sep_dy()), None);
        assert_eq!(menu_row_at(menu_sep_dy() + MENU_SEP_H - 1), None);
        /* 二级入口可点。AM-0004：位置下标 4 → `MENU_ITEMS.len() + 1` = **5** */
        assert_eq!(menu_row_at(menu_tail_dy()), Some(MENU_ITEMS.len() + 1));
        assert_eq!(
            menu_row_at(menu_tail_dy() + MENU_ITEM_H - 1),
            Some(MENU_ITEMS.len() + 1)
        );
        /* 底部内距 / 上内距 / 负数都不命中 —— **逐字保留** */
        assert_eq!(menu_row_at(menu_total_h() - 1), None);
        assert_eq!(menu_row_at(4), None);
        assert_eq!(menu_row_at(-1), None);
        /* AM-0004 新增：**钉住"第 4 个位置就是贴到桌面"**。
           防的是设计 §7.1 那处分派错位 —— 若 `on_mouse` 的 `0..=2` 忘了改，
           点第 4 行会落进二级入口分支（"点了贴到桌面弹出板列表"，不报错不崩）。 */
        assert_eq!(menu_row_at(menu_item_dy(3)), Some(3));
        assert_eq!(MENU_ITEMS[3].2, "peek", "第 4 个位置必须是「贴到桌面」");
    }

    #[test]
    fn sub_panel_geometry() {
        assert_eq!(sub_h(0), 0, "0 块板 = 不该画面板（走置灰 + 提示）");
        assert_eq!(sub_h(1), 10 + MENU_ITEM_H);
        assert_eq!(sub_h(3), 10 + 3 * MENU_ITEM_H + 2 * MENU_GAP);
        assert_eq!(sub_row_dy(0), 5);
        assert_eq!(sub_row_dy(1), 5 + MENU_ITEM_H + MENU_GAP);
        /* 3 块板时面板高度 = 10 + 3*32 + 2*1 = 108（主菜单 150，两块都放得进 1080p） */
        assert_eq!(sub_h(3), 108);
    }

    #[test]
    fn ctrl_b_targets_latest_board() {
        let empty = SnipTargets::default();
        assert!(empty.latest().is_none(), "没有板时 Ctrl+B 不能瞎猜一个目标");
        /* `main.rs::deliver_targets` 已按打开顺序倒序，所以第 0 项 = 最近打开的那块 */
        let ts = SnipTargets {
            boards: vec![
                SnipTarget {
                    key: "tag:参考".into(),
                    label: "参考".into(),
                },
                SnipTarget {
                    key: "coll:1".into(),
                    label: "分组 #1".into(),
                },
            ],
        };
        assert_eq!(ts.latest().map(|t| t.key.as_str()), Some("tag:参考"));
        assert_eq!(ts.get(1).map(|t| t.label.as_str()), Some("分组 #1"));
        assert!(ts.get(2).is_none(), "越界要 None，不能 panic（列表随时可能变短）");
    }
}

#[cfg(test)]
mod icon_tests {
    /*! 图标规则的**可算判据**（AM-0004 §9.2 的 R2 / R3 / R5 / R6）。

        为什么要有这一组：owner 的要求是"图标改得更现代"，而"现代"若不能变成数字，
        验收人就只能凭感觉。这里把四件事钉成纯算术：
          · R2 光学尺寸（一样大）：每个工具图标的外接框长边 14–18、短边 ≥12，
            且"最大的长边 / 最小的长边 ≤ 1.29"（改造前是 17.4 / 11.1 = **1.57**）；
          · R3 描边宽度（一样粗）：`stroke_px(任意尺寸)` 恒等于 `STROKE_PX`
            （改造前一屏三种：1.333 / 1.067 / 0.800）；
          · R5 部件数（去拟物）：每条图标 `parts.len() <= 3`（改造前 sticker / board 是 4）；
          · R6 填充 alpha（去灰阶）：mode==1 的 alpha ∈ {0.85, 0.5}，且 0.5 只准出现在 `fill`
            （改造前还有 blur 的 0.55）。

        **这一组只读 `ICONS` 与 `svg_polys`，不碰 GDI**（`svg_polys` 是纯函数），
        所以它同时是"图标数据本身"的回归网，与离屏预览互不替代。 */

    use super::*;

    /// 17 个**工具**图标（`icon_px` 能映射到的那些）——
    /// 动作图标（copy / save / saveas / pin / board / close / …）不参与 R2：
    /// 它们画在菜单行里，尺寸约束是"不裁字"，不是"和工具图标一样大"。
    const TOOL_ICONS: [&str; 17] = [
        "select", "rect", "ellipse", "line", "arrow", "pen", "marker", "text", "badge", "callout",
        "mosaic", "blur", "block", "sticker", "check", "cross", "image",
    ];

    /// 一条图标所有描边中心线的外接框 `(minx, miny, maxx, maxy)`（viewBox 单位）。
    ///
    /// 只取 mode != 1 的部分？**不** —— 填充块（mosaic / block）本身就是图标的外形，
    /// 把它们的点也算进去才是"这个图标看起来多大"。虚线（mode 2）同理。
    fn icon_bbox(name: &str) -> (f32, f32, f32, f32) {
        let mut minx = f32::MAX;
        let mut miny = f32::MAX;
        let mut maxx = f32::MIN;
        let mut maxy = f32::MIN;
        let mut any = false;
        for (_, _, d) in icon_parts(name) {
            for poly in svg_polys(d) {
                for (x, y) in poly {
                    any = true;
                    minx = minx.min(x);
                    maxx = maxx.max(x);
                    miny = miny.min(y);
                    maxy = maxy.max(y);
                }
            }
        }
        assert!(any, "图标 {name} 解析不出任何点（path 写坏了？）");
        (minx, miny, maxx, maxy)
    }

    /// **R2**：一样大。
    ///
    /// 判定口径：外接框（描边中心线）的**长边** ∈ [14, 18]、**短边** ≥ 12；
    /// 再把 17 个图标的"长边"集合取 `max / min`，必须 ≤ **1.29**。
    ///
    /// 三条**明文例外**（都是"形状本来就该这样"，不是没对齐）：
    /// 1. `select` 是**指针** —— 窄长比什么都像指针，短边 12 是它的下界；
    /// 2. `ellipse` 是**扁的**（16 × 13.2）—— 扁率正是它与 `rect` / `badge` 的区分特征；
    /// 3. `line` 是**对角** —— 外接框 14 × 14，但可见长度是 19.8（对角线上）。
    ///    它的"长边"按外接框算 14，是 17 个里最小的那个，因此也是比值分母。
    #[test]
    fn icon_optical_size_is_consistent() {
        let mut longs: Vec<(f32, &str)> = Vec::new();
        for name in TOOL_ICONS {
            let (x0, y0, x1, y1) = icon_bbox(name);
            let w = x1 - x0;
            let h = y1 - y0;
            let (lng, sht) = if w >= h { (w, h) } else { (h, w) };
            assert!(
                (14.0..=18.0).contains(&lng),
                "图标 {name} 的长边 {lng:.2} 超出 [14, 18]（外接框 {w:.2}×{h:.2}）"
            );
            assert!(
                sht >= 12.0,
                "图标 {name} 的短边 {sht:.2} < 12（外接框 {w:.2}×{h:.2}）"
            );
            longs.push((lng, name));
        }
        let max = longs.iter().cloned().fold((0.0f32, ""), |a, b| if b.0 > a.0 { b } else { a });
        let min = longs.iter().cloned().fold((f32::MAX, ""), |a, b| if b.0 < a.0 { b } else { a });
        let ratio = max.0 / min.0;
        assert!(
            ratio <= 1.29,
            "长边比 {ratio:.3}（{} {:.2} / {} {:.2}）超过 1.29 —— 改造前是 1.57",
            max.1,
            max.0,
            min.1,
            min.0
        );
    }

    /// **R3**：一样粗 —— 同一屏只有一种描边宽度。
    ///
    /// 这条判的是"一致"，不是"等于某个特定数"：回落方案是把 `STROKE_PX` 整体降到 1.35
    /// （全屏同降，仍只有一种粗细）。所以断言写成 `stroke_px(x) == STROKE_PX`，
    /// 只在最后单独断言当前取的是 1.5 —— 真要回落，改那一行断言即可，**不允许**改成分档。
    #[test]
    fn stroke_width_is_uniform() {
        for size in [20.0f32, 16.0, 15.0, 12.0, 24.0, 8.0] {
            assert_eq!(
                stroke_px(size),
                STROKE_PX,
                "stroke_px({size}) 必须等于全屏唯一的 STROKE_PX"
            );
        }
        assert_eq!(STROKE_PX, 1.5, "当前口径是 1.5px（改动前是 1.333/1.067/0.800 三种）");
    }

    /// **R5 / R6 / 条目数**：部件 ≤3、填充 alpha 只有两档、条目恰好 33 条且含 `saveas` / `eraser` / `more`。
    ///
    /// 31 → 32 的唯一原因是**橡皮擦补了专门的图标**：这一版它必须在主条第 7 格上
    /// 可达（实拍如此），而借 `cross` 会跟"叉号图章"撞脸（两条断言都在下面守着）。
    /// 32 → 33 的原因是**主条第 16 格「更多」**：8 个扩展工具的入口格要有自己的图标
    /// （三个横排点），借任何现有图标都会与那一格的语义混淆。
    #[test]
    fn icon_parts_and_fill_alpha_are_within_rules() {
        assert_eq!(
            ICONS.len(),
            33,
            "30 条原有 + saveas + eraser + more；不许顺手再加"
        );
        assert!(
            ICONS.iter().any(|(n, _)| *n == "eraser"),
            "橡皮擦要有自己的图标（主条第 7 格，实拍是一块斜橡皮）"
        );
        assert!(
            ICONS.iter().any(|(n, _)| *n == "saveas"),
            "menu 第 3 行「另存为 PNG」要独立图标（save 缩 0.82 + 右下箭头）"
        );
        assert!(
            ICONS.iter().any(|(n, _)| *n == "more"),
            "主条第 16 格「更多」要有自己的图标（三个横排点）"
        );
        /* 名字不许重复：同一条 path 被两个名字复用就是"共用图标"（AC-26 ③ 的机械防线之一） */
        let mut names: Vec<&str> = ICONS.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before, "ICONS 里有重名条目");

        for (name, parts) in ICONS {
            assert!(
                parts.len() <= 3,
                "图标 {name} 有 {} 个部件（上限 3：每个部件 = 一次独立混合，越多边界越脏）",
                parts.len()
            );
            for (mode, alpha, _) in *parts {
                if *mode == 1 {
                    assert!(
                        *alpha == 0.85 || *alpha == 0.5,
                        "图标 {name} 的填充 alpha {alpha} 不在 {{0.85, 0.5}} 里（R6：去灰阶）"
                    );
                    if *alpha == 0.5 {
                        assert_eq!(
                            *name, "fill",
                            "0.5 只准出现在 `fill`（它是语义：半填充 = 填充开着），出现在 {name}"
                        );
                    }
                }
            }
        }
        /* **AC-26 ③**：任意两条图标的 path 集合两两不同 —— "共用图标"的机械防线。
           放在这一条里而不是另开一条：AC-18 ③ 把本轮新增测试**恰好**定为 4 条
           （T01 三条 + T05 一条），多开一条会破坏那条判据；而"不许复用"本就是
           "图标数据规则"的一部分，与 R5/R6 同域。 */
        for (i, (na, pa)) in ICONS.iter().enumerate() {
            for (nb, pb) in ICONS.iter().skip(i + 1) {
                let same = pa.len() == pb.len()
                    && pa.iter().zip(pb.iter()).all(|(x, y)| x.2 == y.2);
                assert!(!same, "图标 {na} 与 {nb} 的 path 完全相同（共用图标）");
            }
        }
    }
}

/// owner 二轮实拍报的三处（文字输入框底色 / 勾章颜色 / 荧光笔滚轮）的回归网。
///
/// 单独一个模块而不是塞进 `bar_preview`：那个模块是"工具栏离屏预览"的地盘，
/// 这三条钉的是**交互判据**（键色怎么选、图章颜色落在哪、档位怎么换算成笔宽）。
/// 需要借它的两个 ctx 造法（`mk_ctx` / `wheel_ctx`），所以那两个函数放宽到
/// `pub(super)`。
#[cfg(test)]
mod am_fix2_tests {
    use super::bar_preview::{mk_ctx, wheel_ctx};
    use super::*;

    /* ================= owner 二轮实拍报的三处（2026-11-2x） =================
       ①②③ 的判据都被抽成了纯函数 / 可离屏调用的方法，所以三条都能在离屏 DIB 上
       钉死。仍然是同样的话：**"真的上屏了吗"只能人眼看**（色键由 DWM 合成，
       离屏测试里没有窗口树），测试只证"选出来的值是什么"。 */

    /// ⑰ 文字输入框：**没有底色块，也没有边框**，字与插入符直接浮在截图。
    ///
    /// owner：「截图中的文本输入不需要背景色块，将光标改成和其他搜索界面一样」。
    /// 老实现把"主题面板底"当底色刷进 `WM_CTLCOLOREDIT`，于是框内是一整块不透明
    /// 色块 + 1px 边框。现在的底色是**色键**（`edit_key_color`）：键色像素被
    /// `LWA_COLORKEY` 抠成透明，框区域看到的是底图原像素。
    ///
    /// 键色必须同时满足三件事，缺一件就会退化成"另一个 bug"：
    /// ① 不等于墨色 —— 相等的话字形会被整片抠掉（字消失得比"有色块"更严重）；
    /// ② 它的反色等于墨色 —— EDIT 的插入符是 XOR 实心光标，这样光标才是标注色
    ///    （owner 要的"和搜索框一样"）；
    /// ③ 不等于任意主题面板底 —— 否则"看着还是有块底色"，且还得跟主题联动。
    #[test]
    fn text_edit_has_no_block_and_the_caret_stays_ink_coloured() {
        let inks = [
            0xFFFFFF, /* 白（深色主题默认最常用） */
            0x000000, /* 黑 */
            0xF5222D, /* 默认标注红 */
            0xFFF200, /* 黄 */
            0x1A1A18, /* 主题墨色 */
            0x00A2E8, /* 蓝 */
            0x7F7F7F, /* 正 50% 灰：补色只差 1/255 的极端档 */
        ];
        for ink in inks {
            let key = edit_key_color(ink);
            assert_ne!(key, ink, "墨色 {ink:06X} 的键色等于自己 —— 字形会被整片抠掉");
            assert_eq!(
                (!key) & 0x00FF_FFFF,
                ink,
                "墨色 {ink:06X}：插入符（键色的反色）必须回到标注色本身"
            );
            assert_ne!(key, Palette::light().bg, "键色不许撞浅色主题面板底");
            assert_ne!(key, Palette::dark().bg, "键色不许撞深色主题面板底");
            /* 兜底路径（色键挂不上）必须回到"能看清字的不透明底"，而不是键色本身 */
            for pal in [Palette::light(), Palette::dark()] {
                let fallback = edit_fill(ink, pal);
                assert_ne!(
                    fallback, key,
                    "墨色 {ink:06X}：兜底色等于键色 —— 色键失效时会把整块键色画上屏"
                );
            }
        }
        /* 白字的键色必须够暗：抗锯齿边缘是"朝键色过渡"，键色暗 = 白字带一圈暗边
           （截图工具想要的厚度感）；键色亮就变成白字糊在灰雾里。 */
        let white_key = edit_key_color(0xFFFFFF);
        assert!(
            rel_luma(white_key) < 0.02,
            "白字的键色 {white_key:06X} 不够暗，字形边缘会糊成灰雾"
        );
        /* 白字兜底底仍要看得清（这条是上一轮 `edit_fill` 的保证，别一起丢了） */
        assert!(
            contrast_ratio(0xFFFFFF, edit_fill(0xFFFFFF, Palette::light())) > 3.0,
            "兜底底上白字看不清"
        );

        /* **没有边框**之后，文字落点不许跟着挪：客户端原点随边框消失外移了 1px，
           框（窗口）必须跟着内收 1px —— 否则打字看到的位置与提交后落下的位置差
           1px，框一透明这 1px 就是肉眼可见的"字跳了一下"。 */
        let r = text_edit_rect(400, 300, 16, 1400, 900);
        assert_eq!(
            (r[0], r[1]),
            (398, 298),
            "左上角内缩必须还是 2px（老版 3px 里含 1px 边框，边框去掉就只留内距）"
        );
    }

    /// ⑱ 勾章**固定绿色**、叉固定红、贴纸跟标注色；而且颜色必须落在 `Op` 里。
    ///
    /// owner：「更多里面打钩图章应该是绿色才对，而不是红色」。老实现
    /// `Op::Stamp(x, y, c.color, k)` 把**当前标注色**（默认红）当圆底，于是勾章
    /// 画出来是红圆白勾。勾/叉是**语义色**，不跟调色板走。
    ///
    /// 为什么"颜色必须在 op 里"要单独断言：撤销/重做搬的是 op 本身。若只在
    /// `draw_op` 里按种类临时上色，用户改完调色板再重做，旧图章的颜色就会变 ——
    /// 这种 bug 只出现在"撤销之后"，静态读代码很难发现。
    #[test]
    fn check_stamp_is_green_and_the_colour_is_baked_into_the_op() {
        unsafe {
            let (mut c, bmp) = mk_ctx(420, 300, Palette::dark());
            /* 前置条件：当前标注色是默认红 —— 正是 owner 看到"红图章"的那个状态 */
            c.color = 0xF5222D;

            c.tool = Tool::Check;
            c.push_stamp(100, 100);
            c.tool = Tool::Cross;
            c.push_stamp(160, 100);
            c.tool = Tool::Sticker;
            c.push_stamp(220, 100);

            let mut got: Vec<(u32, Stamp)> = Vec::new();
            for op in c.ops.iter() {
                if let Op::Stamp(_, _, col, k) = op {
                    got.push((*col, *k));
                }
            }
            assert_eq!(
                got,
                vec![
                    (STAMP_CHECK_COLOR, Stamp::Check),
                    (STAMP_CROSS_COLOR, Stamp::Cross),
                    (0xF5222D, Stamp::Smiley),
                ],
                "勾/叉必须是固定语义色（不受标注色影响），贴纸仍跟随标注色"
            );

            /* 绿得像绿：G 通道显著高于 R / B；红同理。别让"绿色"变成墨绿灰。 */
            let (r, g, b) = (
                (STAMP_CHECK_COLOR >> 16) & 0xFF,
                (STAMP_CHECK_COLOR >> 8) & 0xFF,
                STAMP_CHECK_COLOR & 0xFF,
            );
            assert!(
                g > r + 40 && g > b + 20,
                "勾章的圆底 {STAMP_CHECK_COLOR:06X} 不够绿（RGB={r},{g},{b}）"
            );
            let (rr, gg, bb) = (
                (STAMP_CROSS_COLOR >> 16) & 0xFF,
                (STAMP_CROSS_COLOR >> 8) & 0xFF,
                STAMP_CROSS_COLOR & 0xFF,
            );
            assert!(
                rr > gg + 40 && rr > bb + 40,
                "叉章的圆底 {STAMP_CROSS_COLOR:06X} 不够红（RGB={rr},{gg},{bb}）"
            );
            /* 白勾压在上面要够清楚：对比度低于 3 的话白笔画会"融"进圆底 */
            for stamp in [STAMP_CHECK_COLOR, STAMP_CROSS_COLOR] {
                assert!(
                    contrast_ratio(0xFFFFFF, stamp) >= 3.0,
                    "{stamp:06X} 上的白笔画对比度只有 {}",
                    contrast_ratio(0xFFFFFF, stamp)
                );
            }

            /* 撤销 → 重做：颜色跟着 op 搬回来（不是绘制期现算的） */
            let undone = c.ops.pop().expect("刚落的图章要能撤销");
            c.redo.push(undone);
            let redone = c.redo.pop().expect("撤销过的一定能重做");
            c.ops.push(redone);
            match c.ops.first() {
                Some(Op::Stamp(_, _, col, Stamp::Check)) => {
                    assert_eq!(*col, STAMP_CHECK_COLOR, "重做后勾章变色了 —— 颜色没落进 op")
                }
                _ => panic!("首个 op 不是勾章（撤销/重做把 op 弄坏了）"),
            }

            /* 真画一遍：圆底确实是绿的（不是只有 Op 里的数字对） */
            let (cx, cy) = (200, 200);
            c.draw_op(&Op::Stamp(cx, cy, STAMP_CHECK_COLOR, Stamp::Check));
            let px = std::slice::from_raw_parts(c.bits as *const u8, (c.w * c.h * 4) as usize);
            /* 取圆内**避开白勾笔画**的一点：勾的三段都在 y-5..+5 之间，
               所以往上取 11px（仍在半径 15 内）拿到的是纯圆底色。 */
            let o = (((cy - 11) * c.w + cx) * 4) as usize;
            let (rr2, gg2, bb2) = (px[o + 2], px[o + 1], px[o]);
            assert_eq!(
                (rr2, gg2, bb2),
                (
                    ((STAMP_CHECK_COLOR >> 16) & 0xFF) as u8,
                    ((STAMP_CHECK_COLOR >> 8) & 0xFF) as u8,
                    (STAMP_CHECK_COLOR & 0xFF) as u8
                ),
                "画出来的勾章圆底不是绿色（取到的 RGB={rr2},{gg2},{bb2}）"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑲ 荧光笔滚轮：**笔画真的变、笔尖预览跟着变、还有「线宽 N」**。
    ///
    /// owner：「荧光笔（H）没法用滚轮控制粗细」。真实卡点是三条叠在一起，
    /// 都不是"滚轮没进来"（`wheel_at` 对荧光笔一直是通的，AM-0007 修 1 的
    /// 主条/二级条死区也已经拆掉了）：
    /// ① 生效笔宽 `width + 8`（9..32）一档只加 1px，3% 的变化落在半透明（`MARKER_ALPHA`）的
    ///    粗线上，肉眼看不出；
    /// ② 预览 `(eff*2).clamp(4,18)` 在 `eff >= 9` 就已经顶到 18 —— **整条区间
    ///    里圆点一动不动**，用户唯一的"尺子"失效；
    /// ③ 下限 9px 意味着"永远画不出细线"。
    ///
    /// 这条测试同时钉住"没回退 AM-0007"：滚轮在画布空白处、主条上、二级条的
    /// 非消费格上都必须继续改宽度。
    #[test]
    fn marker_wheel_changes_the_stroke_and_the_tip_preview() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.tool = Tool::Marker;
            c.subbar_layout();
            c.width = 3;
            c.notice = None;

            /* 荧光笔的生效笔画宽度（走 make_op，和真实落库同一条路） */
            let stroke = |c: &Ctx| -> i32 {
                match c.make_op((0, 0), (10, 10), &[(0, 0), (10, 10)]) {
                    Some(Op::Marker(_, _, w)) => w,
                    _ => panic!("荧光笔没产出 Op::Marker"),
                }
            };

            /* ① 滚轮在画布空白处：**必须改**，而且一档看得出（≥2px） */
            let (x, y) = (400, 300);
            assert!(!c.over_ui(x, y), "前置条件：这一点不在任何面板上");
            let (s0, d0) = (stroke(&c), c.tip_diameter());
            assert!(
                !c.over_ui(x, y) && c.tip_diameter() == d0,
                "前置条件：预览直径要能被读出来"
            );
            assert!(c.wheel_at(x, y, 1, false), "荧光笔上滚轮必须改粗细");
            assert_eq!(c.width, 4, "档位本身 +1");
            assert!(
                stroke(&c) - s0 >= 2,
                "一档只长了 {}px —— 半透明（{:.2}）的粗线上看不出来",
                stroke(&c) - s0,
                MARKER_ALPHA
            );

            /* ② 预览跟着变，而且**低档时不许已经饱和**（这正是老 bug 的形态）。
               注意"一档一变"是做不到的：24 个档位要摊进 4..18 那 14px 直径区间
               （圆点最大 18，格子只有 40 宽），所以判据取"三档之内必须动"。 */
            assert!(
                d0 < 18,
                "低档时笔尖预览已经顶到 18 —— 滚轮再多也没得涨（owner 的'改不动'）"
            );
            c.wheel_at(x, y, 2, false);
            assert!(
                c.tip_diameter() > d0,
                "滚了三档，笔尖预览还一直是 {} —— 预览没跟着档位走",
                d0
            );

            /* ③ 有「线宽 N」，而且报的是**生效笔宽**（和画面上那条线同量级） */
            let (msg, _) = c.notice.clone().expect("改粗细必须给反馈");
            assert_eq!(
                msg,
                format!("线宽 {}", marker_w(c.width)),
                "胶囊不许报内部档位（会变成'数字走 1、画面走 2'）"
            );

            /* ④ 全程单调：从最小滚到最大，笔画一路变粗、预览一路变大、不倒退 */
            c.width = W_MIN;
            c.notice = None;
            let mut prev_s = stroke(&c);
            let mut prev_d = c.tip_diameter();
            let mut changed_d = 0;
            for _ in 0..(W_MAX - W_MIN) {
                let moved = c.wheel_at(x, y, 1, false);
                assert!(moved, "中途滚不动了（width={}）", c.width);
                let (s, d) = (stroke(&c), c.tip_diameter());
                assert!(s > prev_s, "笔画没继续变粗：{prev_s} → {s}");
                assert!(d >= prev_d, "预览圆点变小了：{prev_d} → {d}");
                if d != prev_d {
                    changed_d += 1;
                }
                prev_s = s;
                prev_d = d;
            }
            assert_eq!(c.width, W_MAX, "上滚要停在 W_MAX");
            assert!(
                changed_d >= 8,
                "整条区间里预览圆的直径只变了 {changed_d} 次 —— 又回到'滚了像没滚'"
            );
            assert!(prev_d >= 17, "滚到最大时预览要接近 18（当前 {prev_d}）");

            /* ⑤ 没回退 AM-0007：主条 / 二级条非消费格上滚轮照样改粗细 */
            c.width = 3;
            let bx = c.bar_item_x(5) + bar_w(c.bar_item(5)) / 2;
            let by = c.bar[1] + BAR_H / 2;
            assert!(
                c.wheel_at(bx, by, 1, false),
                "主条上滚轮被吃掉了（AM-0007 修 1 回退了）"
            );
            assert_eq!(c.width, 4);
            if let Some(r) = c.sub_rect(SubKind::Tip) {
                let (sx, sy) = (c.subbar[0] + r[0] + r[2] / 2, c.subbar[1] + r[1] + r[3] / 2);
                c.width = 3;
                assert!(
                    c.wheel_at(sx, sy, 1, false),
                    "二级条笔尖格上滚轮被吃掉了（AM-0007 修 1 回退了）"
                );
                assert_eq!(c.width, 4);
            }

            /* ⑥ 同类饱和 bug 一起收掉：铅笔 / 马赛克的预览也要跟着档位动 */
            for t in [Tool::Pen, Tool::Mosaic] {
                c.tool = t;
                c.width = W_MIN;
                c.eraser_r = ERASER_R_MIN;
                let mut prev = c.tip_diameter();
                let mut moved = 0;
                for _ in 0..(W_MAX - W_MIN) {
                    c.width += 1;
                    let d = c.tip_diameter();
                    if d != prev {
                        moved += 1;
                    }
                    prev = d;
                }
                assert!(moved >= 6, "{t:?} 的笔尖预览在整条区间里只变了 {moved} 次");
            }
            /* 橡皮擦的「大小」是**独立字段**（不跟 `width` 走），四档 5/11/17/23，
               每一档预览都必须更大 —— 老公式下 11 就已经顶到 18。 */
            c.tool = Tool::Eraser;
            let mut prev = c.tip_diameter();
            assert_eq!(prev, 4, "最小档 {ERASER_R_MIN} 的预览必须是最小的 4");
            for r in [11, 17, 23] {
                c.eraser_r = r;
                let d = c.tip_diameter();
                assert!(d > prev, "橡皮半径 {r} 的预览没变大（{prev} → {d}）");
                prev = d;
            }
            assert_eq!(prev, 18, "最大档 {ERASER_R_MAX} 的预览必须顶到 18（格子上限）");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑳ Esc 收输入框：**键还按着的时候只登记，不许动窗口与焦点**。
    ///
    /// E2E 用例 16 二轮（QA 2026-11-2x 报的真机 bug，产品级：用户丢掉整张截图）。
    /// 真机时序：`t=0 focus=EDIT` → `t≈20 focus=overlay`（输入框已销毁、焦点已还）
    /// → `t≈40 overlay GONE`，`runtime.log` 出 `snip native cancel`。
    ///
    /// 根因是**时序**不是分支：在 Esc **仍按下**时 `DestroyWindow(EDIT)` + `SetFocus(覆盖层)`，
    /// 系统会把这一记仍按着的键**补投一次**给新焦点窗口 → 覆盖层收到第二记
    /// `WM_KEYDOWN(0x1B)`，而 `editor` 已清 0，正好落进"兜底 → 取消会话"。
    /// 10ms / 90ms 两种按压时长都复现，正是因为补投发生在**焦点搬家那一刻**，
    /// 与按住多久无关。
    ///
    /// 修法的判据只有一条，本条测试就钉它：**键按着时 `editor` 必须还在**
    /// （焦点于是留在 EDIT 上，键没有换过窗口 → "补投"结构上不可能发生）。
    #[test]
    fn esc_close_waits_for_the_key_release() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.tool = Tool::Text;
            c.editor = 0x1234;
            c.editing = Some((200, 200));

            /* ① 键按着：算"消费"（调用方不许再走 cancel），但**窗口与焦点一个都不动** */
            assert!(
                c.esc_closes_editor_with(true),
                "键按着时这一记 Esc 仍算被输入框消费（否则当场走取消）"
            );
            assert_eq!(
                c.editor, 0x1234,
                "键还按着就把 EDIT 销毁了 —— 焦点会搬走，系统随即补投那一记键"
            );
            assert!(c.editing.is_some(), "待收尾期间锚点不许先清（要能接着收）");
            assert!(c.close_pending.is_some(), "必须登记待收尾");
            assert!(c.done.is_none(), "会话不许被取消");

            /* ② 键还按着又来一记（自动重复 / 补投的前兆）：仍然只登记，且不重复记账
               （重复记账会把兜底超时一直往后推，输入框可能永远收不掉） */
            let first = c.close_pending.expect("刚登记过");
            assert!(c.esc_closes_editor_with(true));
            assert_eq!(
                c.close_pending.map(|t| t.elapsed().as_millis()),
                Some(first.elapsed().as_millis()),
                "重复登记把兜底超时往后推了"
            );
            assert!(!c.finish_pending_editor_close(true), "键按着不许收尾");
            assert_eq!(c.editor, 0x1234);

            /* ③ 键抬起（消息循环探到 key_up）：这一下才真收，且**依然不取消会话** */
            assert!(
                c.finish_pending_editor_close(false),
                "键抬起后必须真的收掉输入框（否则盒子会挂住关不掉）"
            );
            assert_eq!(c.editor, 0, "键抬起后 EDIT 必须被销毁");
            assert!(c.editing.is_none());
            assert!(c.close_pending.is_none(), "收完不许留待收标记");
            assert!(
                c.done.is_none(),
                "收输入框不是取消会话 —— 这条正是 QA 报的那次丢图"
            );

            /* ④ 已经没有待收的了：再探一次不许动任何东西 */
            assert!(!c.finish_pending_editor_close(false), "没有待收时不该有动作");

            /* ⑤ 期间被别的路（点击提交）收掉了：待收标记必须跟着清，不许对着空句柄再收 */
            c.editor = 0x1234;
            c.editing = Some((200, 200));
            assert!(c.esc_closes_editor_with(true));
            assert!(c.close_pending.is_some());
            c.commit_text();
            assert_eq!(c.editor, 0);
            assert!(
                c.close_pending.is_none(),
                "commit 之后待收标记还在 —— 下一轮消息循环会对着空句柄再收一次"
            );
            assert!(!c.finish_pending_editor_close(false));

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ㉑ 兜底超时：键态丢失（抬起消息永远不来）时，输入框不许变成关不掉的隐形框。
    ///
    /// `EDIT_CLOSE_PENDING_MAX_MS` 之后即使还读到"键按着"也强行收尾。
    /// 用的是真实时钟，所以这里把登记时刻**倒拨**到窗口之外，不去真睡 1.2 秒。
    #[test]
    fn pending_esc_close_gives_up_and_closes_anyway() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.editor = 0x1234;
            c.editing = Some((200, 200));
            assert!(c.esc_closes_editor_with(true));
            assert_eq!(c.editor, 0x1234, "前置条件：先登记待收尾");

            let back = std::time::Duration::from_millis(EDIT_CLOSE_PENDING_MAX_MS + 50);
            c.close_pending = Some(
                std::time::Instant::now()
                    .checked_sub(back)
                    .expect("Instant 支持往前拨"),
            );
            assert!(
                c.finish_pending_editor_close(true),
                "超过兜底时限后，即使键态还写着「按下」也必须收尾（否则框永远关不掉）"
            );
            assert_eq!(c.editor, 0);
            assert!(c.close_pending.is_none());
            assert!(c.done.is_none(), "兜底收尾同样不是取消会话");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ㉒ **一记物理 Esc 只许消费一次**（P0：收掉输入框后整场被取消）。
    ///
    /// 这是用例 16 二道的第二层防线，独立于"延迟收尾"那一层。
    ///
    /// 那第二记 0x1B 的来源只有三种可能 —— (a) 系统把仍按下的键**补投**给新焦点窗口、
    /// (b) 键盘**自动重复**、(c) 消息队列里本来就有**两条**。三种都可能，而闸门对三种
    /// 一视同仁：**只要这一记物理按键已经被输入框消费过，后面冒出来的 0x1B 一律丢弃**，
    /// 直到 Esc 物理抬起 —— 所以不必先判明是哪一种才敢修。
    ///
    /// 判据（不测 happy path，四条边界全测）：
    /// ① 消费第一记 → 上闸、`done` 仍 None、editor 待收；
    /// ② 补投的第二记 / 自动重复的第 N 记 → `esc_exits_session()` 返回 false 且 `done` 仍 None；
    /// ③ 键**还按着**时闸门不许放行（按时间清会漏掉自动重复）；
    /// ④ 键抬起 → 放行；再来一记（新的物理按压）→ 必须能 cancel（"再按一次退出"不许丢）。
    #[test]
    fn a_single_physical_esc_is_consumed_only_once() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.editor = 0x1234;
            c.editing = Some((200, 200));

            /* ① 第一记被输入框消费 → 上闸，但会话还活着 */
            assert!(c.esc_closes_editor_with(true), "输入框开着时 Esc 归输入框");
            assert!(c.esc_swallow, "消费掉一记 Esc 必须上闸");
            assert!(c.done.is_none(), "收输入框不是取消会话");
            assert!(!c.clear_esc_swallow_if_released(true), "键还按着，闸门不许放行");
            assert!(c.esc_swallow, "键还按着，闸门必须还在");

            /* ② 补投的那一记（editor 已是 0 / 正在待收尾）：落进"退出会话"必须被丢弃 */
            assert!(
                !c.esc_exits_session(),
                "同一记物理按键的补投不许退出会话 —— 这就是 QA 报的那次丢图"
            );
            assert!(c.done.is_none(), "会话必须活着、标注必须还在");

            /* ③ 自动重复连发多记：一样丢弃（键没抬起来之前都算同一次按压） */
            for i in 0..5 {
                assert!(!c.esc_exits_session(), "自动重复第 {i} 记也不许退出");
            }
            assert!(c.done.is_none());

            /* ④ 键抬起 → 闸门放行；再来一记是**新的按压**，必须退出会话 */
            assert!(c.clear_esc_swallow_if_released(false), "抬起之后必须放行");
            assert!(!c.esc_swallow);
            assert!(c.esc_exits_session(), "抬起后再按一记必须能退出会话");
            match &c.done {
                Some(d) => assert_eq!(d.action, "cancel", "退出会话必须是 cancel 动作"),
                None => panic!("这一记必须置 done=cancel（\"再按一次退出\"不许丢）"),
            }

            /* ⑤ 反面：没有输入框时第一记就该退出 —— 闸门不许做成"永远吞第一下" */
            let (mut c2, bmp2) = wheel_ctx();
            assert!(!c2.esc_closes_editor_with(false), "没有输入框时 Esc 不归输入框");
            assert!(!c2.esc_swallow, "没消费过就不该上闸");
            assert!(c2.esc_exits_session(), "第一记 Esc 必须能退出会话");
            assert!(c2.done.is_some());
            DeleteDC(c2.mem);
            DeleteObject(bmp2);

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ㉓ 闸门与"延迟收尾"两层的**合流**：按真机时序走一遍。
    ///
    /// ㉒ 测的是闸门本身，这条测两层**一起**的行为 —— 中间任何一层被改坏
    /// （把 `esc_swallow` 改成消费时立刻清、或把延迟收尾去掉），这里都会红。
    #[test]
    fn esc_replay_is_swallowed_end_to_end() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.editor = 0x1234;
            c.editing = Some((200, 200));

            /* t0 物理按下：轮询 / WM_KEYDOWN 都走这条路 → 只登记待收尾，不动焦点 */
            assert!(c.esc_closes_editor_with(true));
            assert_eq!(c.editor, 0x1234, "键按着时 EDIT 必须还在（焦点没搬）");
            assert!(c.close_pending.is_some() && c.esc_swallow);

            /* t0+ε 系统补投的那一记 0x1B：闸门挡住，且**不能**顺手把待收尾弄丢 */
            assert!(!c.esc_exits_session());
            assert!(c.close_pending.is_some(), "补投的那一记不许影响待收尾");
            assert!(c.done.is_none());

            /* t1 抬起：这一下才真收（焦点此刻才搬到覆盖层，而键已经全抬起） */
            assert!(!c.finish_pending_editor_close(true), "键还按着不许收");
            assert!(c.finish_pending_editor_close(false), "抬起后必须真收");
            assert_eq!(c.editor, 0);
            /* 收尾那一步在消息循环里与闸门复位同批进行：键已抬起 → 放行 */
            assert!(
                c.clear_esc_swallow_if_released(false),
                "抬起后闸门必须放行，否则\"再按一次退出\"会永远落空"
            );
            assert!(c.done.is_none(), "收输入框全程都不许取消会话");

            /* t2 用户再按一次 Esc（新的物理按压）→ 退出会话 */
            assert!(c.esc_exits_session());
            assert!(c.done.is_some());

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ㉔ **兜底强收（按住 Esc 超过 1200ms）不许把补投口子开回来**。
    ///
    /// lead / QA 各自点过同一个口子：`finish_pending_editor_close` 的超时那条路是
    /// **唯一"键还按着也搬焦点"** 的地方 —— 键按着、焦点却搬回覆盖层，补投的前提
    /// （`WM_KEYDOWN 0x1B` 落到 `editor == 0` 的覆盖层）就重新凑齐了。
    /// 用户侧触发极简单：**按住 Esc 不放**（"按了没反应，多按一会儿"）。
    ///
    /// 判据：强收那一刻必须**闩已置上**，紧随其后的一记 0x1B 必须被吞（`done` 仍 None）；
    /// 抬键清闩之后再来一记，必须能 cancel（层级不许被压平）。
    #[test]
    fn force_close_while_esc_held_still_swallows_the_replay() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.editor = 0x1234;
            c.editing = Some((200, 200));

            /* ① 按住 Esc：只登记待收尾（闩已置），EDIT 与焦点都还在 */
            assert!(c.esc_closes_editor_with(true));
            assert!(c.esc_swallow && c.close_pending.is_some());
            assert_eq!(c.editor, 0x1234);

            /* ② 超时到点、键仍按着 → 强行收尾（这一步就是"违禁操作"现场） */
            let back = std::time::Duration::from_millis(EDIT_CLOSE_PENDING_MAX_MS + 50);
            c.close_pending = Some(
                std::time::Instant::now()
                    .checked_sub(back)
                    .expect("Instant 支持往前拨"),
            );
            assert!(
                c.finish_pending_editor_close(true),
                "超过兜底时限后必须强行收尾（否则框关不掉）"
            );
            assert_eq!(c.editor, 0, "强收之后 EDIT 必须没了");
            assert!(c.close_pending.is_none());
            assert!(
                c.esc_swallow,
                "强收时键还按着 —— 闩必须按着，否则紧接着的补投就会 cancel"
            );
            assert!(c.done.is_none());

            /* ③ 补投的那一记 0x1B（落在 editor==0 的覆盖层上）→ 必须被吞 */
            assert!(
                !c.esc_exits_session(),
                "兜底强收之后的补投不许退出会话 —— 这就是长按 Esc 丢图的现场"
            );
            assert!(c.done.is_none(), "长按 Esc 也不许丢整张截图");

            /* ④ 键还按着期间再连发几记（自动重复）：继续吞 */
            for _ in 0..3 {
                assert!(!c.esc_exits_session());
            }
            assert!(c.done.is_none());

            /* ⑤ 抬起 → 清闩；再来一记（新的物理按压）必须能 cancel */
            assert!(!c.clear_esc_swallow_if_released(true), "键还按着不许清闩");
            assert!(c.esc_swallow);
            assert!(c.clear_esc_swallow_if_released(false), "抬起之后必须清闩");
            assert!(!c.esc_swallow);
            assert!(c.esc_exits_session(), "抬起后再按一记必须能退出会话");
            match &c.done {
                Some(d) => assert_eq!(d.action, "cancel"),
                None => panic!("层级被压平了：清闩后的 Esc 退不出去"),
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ㉕ 反向保险：**正常路径（抬键触发收尾）也不许把下一记 Esc 吃掉**。
    ///
    /// 闩是"一次物理按压"的作用域，不是"收过一次输入框就一直吞"。
    /// 这条与 ㉔ ⑤ 一起把"晚一步吞掉用户下一记 Esc"这条反向风险钉死 ——
    /// P0 修过头会变成"Esc 退出不灵"，同样是产品 bug。
    #[test]
    fn normal_close_does_not_poison_the_next_esc() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.editor = 0x1234;
            c.editing = Some((200, 200));

            /* 按住 → 抬起 → 收尾（正常路径，完全走生产顺序） */
            assert!(c.esc_closes_editor_with(true));
            assert!(c.finish_pending_editor_close(false), "抬起后真收");
            assert!(c.clear_esc_swallow_if_released(false), "同批清闩");
            assert_eq!(c.editor, 0);
            assert!(c.done.is_none());

            /* 下一记 Esc 必须立刻生效（不进任何"刚收过框"的冷却） */
            assert!(c.esc_exits_session(), "收过输入框之后的下一记 Esc 必须能退出");
            assert!(c.done.is_some());

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }
}

#[cfg(test)]
mod b4_tests {
    /*! owner 0.6.12 那六项的**纯逻辑**单测。

        为什么都放在这里：这六项里有五项是"像素 / 几何 / 状态机"，全都能脱离窗口树
        验；唯一验不了的是"真机上插入符长什么样""贴图窗是不是真的沉到覆盖层之下"
        —— 那两条只能装机看（`TopmostGuard` 与 `CreateCaret` 都需要真窗口）。

        跑法：`cargo test --release --manifest-path src-tauri/Cargo.toml b4_` */

    use super::bar_preview::{mk_ctx, wheel_ctx};
    use super::*;

    /* ================= ③ 线头 / 线尾可自定义 ================= */

    /// ③-a 端点几何：四档各自给出不同的形状，且都以 `tip` 为基准。
    ///
    /// 钉的是"点了有没有可见变化"：`无` 必须什么都不画，`平头` 必须画出一条
    /// **垂直于线身**的横杠 —— 这两档最容易写成同一个样子。
    #[test]
    fn b4_end_style_geometry_is_distinct() {
        let tip = (100i32, 50i32);
        /* 方向向量要给**真实长度**（100px）：`end_shape` 按长度截断箭头，
           传单位向量的话箭头会缩成 1px —— 那正是二级条预览要避开的坑。 */
        let right = (100.0f32, 0.0f32);

        assert!(end_shape(tip, right, 3, EndStyle::None).is_none(), "「无」不许画任何东西");

        /* 箭头：尖点必须**就是** tip（否则箭头会离开线头，中间断一截） */
        match end_shape(tip, right, 3, EndStyle::Arrow) {
            Some(EndShape::Triangle(p)) => {
                assert_eq!(p[0], tip, "三角的尖必须在端点上");
                /* 另外两点在 tip 左侧（方向向右），且上下近似对称（取整误差 ≤1px） */
                assert!(p[1].0 < tip.0 && p[2].0 < tip.0, "三角朝右张开：{p:?}");
                let up = (p[1].1 - tip.1).abs();
                let down = (tip.1 - p[2].1).abs();
                assert!(
                    (up - down).abs() <= 1,
                    "三角必须上下对称（取整误差 ≤1px）：{p:?} → {up} vs {down}"
                );
            }
            other => panic!("箭头该给三角，实际 {other:?}"),
        }

        /* 圆头：圆心在 tip，半径随线宽变大 */
        match (
            end_shape(tip, right, 2, EndStyle::Round),
            end_shape(tip, right, 12, EndStyle::Round),
        ) {
            (Some(EndShape::Disc(cx1, cy1, r1)), Some(EndShape::Disc(cx2, cy2, r2))) => {
                assert_eq!((cx1, cy1), tip, "圆头圆心必须在端点上");
                assert_eq!((cx2, cy2), tip);
                assert!(r2 > r1, "线宽变大，圆头半径要跟着变大：{r1} → {r2}");
            }
            other => panic!("圆头该给圆盘，实际 {other:?}"),
        }

        /* 平头：横杠垂直于线身（方向向右时 = 竖杠），两端分别探到端点的上下两侧 */
        match end_shape(tip, right, 4, EndStyle::Square) {
            Some(EndShape::Bar(a, b)) => {
                assert_eq!(a.0, b.0, "方向向右时，平头的横杠必须是竖的：{a:?} {b:?}");
                assert!(
                    (a.1 - tip.1) * (b.1 - tip.1) < 0,
                    "横杠两端必须在端点的两侧（跨过线头）：tip={tip:?} a={a:?} b={b:?}"
                );
            }
            other => panic!("平头该给横杠，实际 {other:?}"),
        }
        /* 反方向（向左）时横杠仍是竖的（垂直不变性） */
        match end_shape(tip, (-1.0, 0.0), 4, EndStyle::Square) {
            Some(EndShape::Bar(a, b)) => assert!(
                (a.0 - b.0).abs() <= 1,
                "反方向时横杠仍应是竖的（只差取整）：{a:?} {b:?}"
            ),
            other => panic!("平头该给横杠，实际 {other:?}"),
        }
    }

    /// ③-b 四档轮换是**闭环**（点四次回到原档），且默认档就是 0.6.11 的样子。
    #[test]
    fn b4_end_style_cycles_and_defaults() {
        let mut s = EndStyle::Arrow;
        let mut seen = Vec::new();
        for _ in 0..EndStyle::ALL.len() {
            seen.push(s);
            s = s.next();
        }
        assert_eq!(s, EndStyle::Arrow, "轮换一圈必须回到起点");
        assert_eq!(seen.len(), 4, "至少四档：箭头 / 无 / 圆头 / 平头");
        for want in [EndStyle::Arrow, EndStyle::None, EndStyle::Round, EndStyle::Square] {
            assert!(seen.contains(&want), "缺了 {want:?} 这一档");
            assert!(!want.label().is_empty(), "{want:?} 没有标签");
        }

        unsafe {
            let (c, bmp) = mk_ctx(200, 120, Palette::dark());
            assert_eq!(c.arrow_head, EndStyle::None, "默认头 = 无（0.6.11 的样子）");
            assert_eq!(c.arrow_tail, EndStyle::Arrow, "默认尾 = 箭头（0.6.11 的样子）");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ③-c 样式**必须落进 op**：改完当前样式，之前那条箭头的头尾不许跟着变。
    ///
    /// 这条是"撤销 / 重做会不会变形"的硬约束：`ops` 里存的就是 op 本身，
    /// 只有把 (head, tail) 存进 op，重做才是"原来那条"。
    #[test]
    fn b4_arrow_styles_are_frozen_into_the_op() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.tool = Tool::Arrow;
            let first = c.make_op((100, 100), (200, 100), &[]).expect("箭头要生成 op");
            /* 换一套样式再画一条 */
            c.arrow_head = EndStyle::Round;
            c.arrow_tail = EndStyle::Square;
            let second = c.make_op((100, 140), (200, 140), &[]).expect("箭头要生成 op");
            match (&first, &second) {
                (
                    Op::Arrow(_, _, _, _, h1, t1),
                    Op::Arrow(_, _, _, _, h2, t2),
                ) => {
                    assert_eq!((*h1, *t1), (EndStyle::None, EndStyle::Arrow), "第一条的头尾被后来的样式改了");
                    assert_eq!((*h2, *t2), (EndStyle::Round, EndStyle::Square), "第二条没吃到当前样式");
                }
                _ => panic!("两条都该是 Op::Arrow"),
            }

            /* 两头都「无」= 直线：画出来必须**没有任何装饰**（等价于 `Tool::Line` 的效果） */
            c.arrow_head = EndStyle::None;
            c.arrow_tail = EndStyle::None;
            let both_none = c.make_op((100, 180), (200, 180), &[]).expect("箭头要生成 op");
            match both_none {
                Op::Arrow(p0, p1, _, _, h, t) => {
                    assert_eq!(p0, (100, 180));
                    assert_eq!(p1, (200, 180));
                    assert!(end_shape(p1, (100.0, 0.0), 3, t).is_none(), "尾「无」不该画装饰");
                    assert!(end_shape(p0, (-100.0, 0.0), 3, h).is_none(), "头「无」不该画装饰");
                }
                _ => panic!("两头都「无」仍然是 Op::Arrow（只是不画装饰）"),
            }

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= ② 插入符 ================= */

    /// ② 插入符像素：**1px 宽**、高 = 字号、颜色 = 标注色。
    ///
    /// 真机上"是不是一条细线"只能看截图，但"交给系统的位图是什么"可以钉死。
    #[test]
    fn b4_caret_is_one_pixel_wide_and_ink_coloured() {
        let ink = 0x1A2B3C;
        let px = caret_pixels(ink, 18);
        assert_eq!(px.len(), 18 * 4, "位图长度 = 高 × 4（1px 宽）");
        for row in px.chunks_exact(4) {
            assert_eq!(row[3], 255, "插入符必须不透明");
            assert_eq!(row[0], 0x3C, "B 通道 = 标注色的蓝");
            assert_eq!(row[1], 0x2B, "G 通道");
            assert_eq!(row[2], 0x1A, "R 通道");
        }
        /* 字号夹紧：太小看不见、太大是调用方算错了 */
        assert_eq!(caret_pixels(ink, 1).len(), 6 * 4, "下限收到 6px");
        assert_eq!(caret_pixels(ink, 100_000).len(), 400 * 4, "上限收到 400px");
    }

    /* ================= ⑤ 长截图 ================= */

    /// ⑤-a 重叠检测：造一块"上一帧"，再按已知偏移造"这一帧"，必须解出那个偏移。
    ///
    /// 覆盖三种情况：正常重叠、完全没动（重叠 = 整帧）、完全没重叠（None）。
    #[test]
    fn b4_long_overlap_finds_the_scroll_amount() {
        const W: i32 = 4;
        /* 一帧 10 行，每行内容由行号决定（B = 行号×10），够唯一 */
        let frame = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (W * h * 4) as usize];
            for y in 0..h {
                for x in 0..W {
                    let o = ((y * W + x) * 4) as usize;
                    v[o] = ((from + y) * 10) as u8;
                    v[o + 1] = 0;
                    v[o + 2] = 200;
                    v[o + 3] = 255;
                }
            }
            v
        };

        /* 上一帧 = 行 0..10；这一帧滚了 4 行 = 行 4..14 → 重叠 = 6 行。
           最后一参 = "上一滚学到的步进"，这里全部传 None（= 没有历史）。 */
        let prev = frame(0, 10);
        let new = frame(4, 10);
        assert_eq!(
            stack_overlap(&prev, 10, &new, 10, W, None),
            Some(6),
            "重叠 6 行"
        );

        /* 完全没动（内容相同）→ 重叠 = 整帧（调用方据此判定"没有新内容"）。
           ⚠️ 这条**必须**是 10 而不是"100 行附近的某个解"：整帧相同时若挑出
           step>0 的解，就会把上一帧的尾巴再追加一遍（每滚一次多一条重复带）。 */
        assert_eq!(stack_overlap(&prev, 10, &prev, 10, W, None), Some(10));

        /* 没有任何重叠（行号完全不交叠）→ None */
        let far = frame(100, 10);
        assert_eq!(stack_overlap(&prev, 10, &far, 10, W, None), None);

        /* 参数非法一律 None（不许 panic） */
        assert_eq!(stack_overlap(&prev, 0, &new, 10, W, None), None);
        assert_eq!(stack_overlap(&prev, 10, &new, 10, 0, None), None);
        assert_eq!(stack_overlap(&[], 10, &new, 10, W, None), None);
    }

    /// ⑤-b 追加：只接 `k..` 那一段；`k >= 帧高`（没新内容）必须拒绝。
    ///
    /// `long_append` 现在是**按值**收 `cur`（省掉一份全量拷贝），失败时用
    /// `Err(cur)` 把累计像素退回 —— 所以断言从 `.is_none()` 变成 `.is_err()`，
    /// 语义完全一样（都是"拒绝"）。
    #[test]
    fn b4_long_append_only_takes_new_rows() {
        let cur = LongShot {
            px: vec![9u8; 4 * 2 * 4], /* 2 行 × 4px */
            w: 4,
            h: 2,
        };
        let frame = vec![1u8; 4 * 5 * 4]; /* 5 行 */
        let ls = long_append(cur.clone(), &frame, 5, 2)
            .ok()
            .expect("有 3 行新内容");
        assert_eq!(ls.h, 5, "2 行 + (5-2) 行 = 5 行");
        assert_eq!(ls.px.len(), (4 * 5 * 4) as usize);
        /* 前 2 行是旧的（9），后 3 行是新的（1） */
        assert_eq!(ls.px[0], 9);
        assert_eq!(ls.px[(2 * 4 * 4) as usize], 1);

        /* 拒绝时必须把手里的 LongShot **原样**还回来（调用方要放回 long_shot） */
        let back = long_append(cur.clone(), &frame, 5, 5)
            .err()
            .expect("没有新行时必须拒绝");
        assert_eq!((back.w, back.h), (4, 2), "拒绝时累计像素必须原样退回");
        assert!(long_append(cur, &frame, 5, 9).is_err(), "重叠超过帧高也必须拒绝");
    }

    /// ⑤-c 进入长截图：第一帧 = **冻结帧**的选区像素（不是压暗后的合成结果）。
    #[test]
    fn b4_enter_long_takes_the_frozen_frame() {
        unsafe {
            let (mut c, bmp) = mk_ctx(300, 200, Palette::dark());
            c.sel = Some([10, 20, 40, 30]);
            c.areas = vec![[10, 20, 40, 30]];
            /* base 是 BGRA；给 (10,20) 写一个可辨认的像素 */
            let o = ((20 * 300 + 10) * 4) as usize;
            c.base[o] = 0x11; /* B */
            c.base[o + 1] = 0x22; /* G */
            c.base[o + 2] = 0x33; /* R */
            c.enter_long();
            assert!(c.long_on, "必须进入长截图模式");
            let ls = c.long_shot.clone().expect("必须拼好第一帧");
            assert_eq!((ls.w, ls.h), (40, 30), "取样矩形 = 选区");
            assert_eq!(&ls.px[0..4], &[0x33, 0x22, 0x11, 255], "BGRA → RGBA 且不透明");
            assert_eq!(c.long_rect, [10, 20, 40, 30], "取样矩形要定死");
            assert_eq!(c.areas.len(), 1, "长截图模式只允许一块");

            /* Esc 语义：只关模式、**不丢结果** */
            c.exit_long();
            assert!(!c.long_on, "exit_long 之后不再是长截图模式");
            assert!(c.long_shot.is_some(), "结果必须留着（交付时还要用）");

            /* 改选区 = 结果作废（并说一句） */
            c.drop_long();
            assert!(c.long_shot.is_none(), "改选区必须丢弃长图");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-d 长截图模式下滚轮**不再改线宽**，而且真的能把新的一帧接上去。
    ///
    /// 抓帧那一步在单测里被 `cfg(test)` 关掉（它会滚走用户桌上的窗口、把桌面截进来），
    /// 所以这里分两段：
    /// ① 走 `wheel_at` 证明"滚轮改的是长截图、不是线宽"；
    /// ② 直接喂假帧给 `long_accept_frame`，证明"重叠多少就只接多少"。
    #[test]
    fn b4_long_mode_steals_the_wheel_and_stitches_frames() {
        /* 宽度 4 的行块：每行内容由行号唯一决定 */
        let rows = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (4 * h * 4) as usize];
            for y in 0..h {
                for x in 0..4 {
                    let o = ((y * 4 + x) * 4) as usize;
                    v[o] = ((from + y) * 7) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.enter_long();
            assert!(c.long_on, "前置条件：进了长截图模式");
            let w0 = c.width;
            /* 抓帧在单测里恒失败（返回 true = "这一下被长截图吃掉了"）。
               **ticks 取 -1**：Windows 的 delta<0 = 滚轮向下，那才是该被接受的方向
               （符号写反过一次，见 `long_scroll` 的 ⚠️ 段）。 */
            let _ = c.wheel_at(200, 200, -1, false);
            assert_eq!(c.width, w0, "长截图模式下滚轮不许再改线宽");

            /* ② 喂一帧：上一帧 = 行 0..10，新帧 = 行 4..14 → 重叠 6 行 → 新增 4 行 */
            c.long_shot = Some(LongShot {
                px: rows(0, 10),
                w: 4,
                h: 10,
            });
            c.long_rect = [0, 0, 4, 10];
            assert!(c.long_accept_frame(&rows(4, 10), 10), "有重叠就该接上");
            let ls = c.long_shot.clone().expect("必须还在");
            assert_eq!(ls.h, 14, "10 行 + (10-6) 行 = 14 行");
            /* 新长图的最后一行必须是新帧的最后一行（行号 13） */
            let last = ((13 * 4) * 4) as usize;
            assert_eq!(ls.px[last], (13 * 7) as u8, "尾巴接错了");

            /* 再喂一帧**没有任何重叠**的：必须拒绝，且不许把长图改坏 */
            let before = c.long_shot.as_ref().unwrap().h;
            assert!(!c.long_accept_frame(&rows(900, 10), 10), "无重叠必须拒绝");
            assert_eq!(c.long_shot.as_ref().unwrap().h, before, "拒绝时不许改长图");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-f **框内画面必须跟着滚**（owner 2026-12-02：「滚动一下就闪一下，
    /// 并且截图框内还保持不变，用户理解不了」）。
    ///
    /// 判据：接帧成功后，`base` 的取样矩形里必须出现**这一帧**的像素
    /// （RGBA→BGRA 换序），屏幕上的框才看得出"页面真的滚了"。
    /// 拒绝的帧（无重叠）不许动 `base`。
    #[test]
    fn b4_long_frame_updates_the_visible_rect() {
        let rows = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (4 * h * 4) as usize];
            for y in 0..h {
                for x in 0..4 {
                    let o = ((y * 4 + x) * 4) as usize;
                    v[o] = ((from + y) * 7) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.enter_long();
            c.long_shot = Some(LongShot {
                px: rows(0, 10),
                w: 4,
                h: 10,
            });
            /* 取样矩形放在 (10, 20)，避开 wheel_ctx 选区边界上的别的东西 */
            c.long_rect = [10, 20, 4, 10];
            let frame = rows(4, 10); // 重叠 6 行 → 接上
            assert!(c.long_accept_frame(&frame, 10));

            /* base 的取样矩形必须变成这一帧：base[ry+yy][rx+x] = frame[yy][x]（BGR 换序） */
            for yy in [0i32, 5, 9] {
                for x in [0i32, 3] {
                    let di = (((20 + yy) as usize) * (c.w as usize) + (10 + x) as usize) * 4;
                    let si = ((yy as usize) * 4 + x as usize) * 4;
                    assert_eq!(c.base[di], frame[si + 2], "B 通道（{yy},{x}）");
                    assert_eq!(c.base[di + 1], frame[si + 1], "G 通道（{yy},{x}）");
                    assert_eq!(c.base[di + 2], frame[si], "R 通道（{yy},{x}）");
                }
            }
            /* 框外一个点不许被写（只写取样矩形） */
            let out = ((20usize) * (c.w as usize) + 9) * 4;
            assert_eq!(c.base[out], 0, "取样矩形左边一列不许被写");

            /* 拒绝的帧不许动 base：先记快照，喂无重叠帧，再比对 */
            let snap = c.base.clone();
            assert!(!c.long_accept_frame(&rows(900, 10), 10), "无重叠必须拒绝");
            assert_eq!(c.base, snap, "拒绝时 base 不许被改");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-e **滚轮方向**：向下（`ticks < 0`）必须被接受、向上必须被拒。
    ///
    /// 这条是 QA 0.6.12 真机验收抓出来的那个 bug 的回归：首版把守卫写成了
    /// `if ticks < 0 { 拒绝 }`，于是"按提示往下滚"反而没反应、向上滚才拼得上。
    ///
    /// 判据不止看文案，而是**看长图有没有真的变长**：用 `LONG_TEST_SHOT` 注入一张
    /// "往下滚了 4 行"的假帧，走完整的 `wheel_at → long_scroll → long_accept_frame`
    /// 链路 —— 向下滚必须把 10 行拼成 14 行；向上滚必须**一行都不加**。
    /// （真抓屏在 test 构建里被 `cfg(test)` 关掉，绝不真去滚桌面。）
    #[test]
    fn b4_long_wheel_down_is_accepted_and_up_is_rejected() {
        /* 宽度 4 的行块：每行内容由行号唯一决定 */
        let rows = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (4 * h * 4) as usize];
            for y in 0..h {
                for x in 0..4 {
                    let o = ((y * 4 + x) * 4) as usize;
                    v[o] = ((from + y) * 7) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.enter_long();
            assert!(c.long_on, "前置条件：进了长截图模式");

            /* 把长图换成可辨认的"10 行"，取样矩形对齐到 [0,0,4,10] */
            c.long_shot = Some(LongShot {
                px: rows(0, 10),
                w: 4,
                h: 10,
            });
            c.long_rect = [0, 0, 4, 10];

            /* 向下（-1）：注入"往下滚 4 行"的假帧 → 必须真的拼上去（10 → 14）。
               注入口是**队列**（一轮"滚+抓"要连抓两张判停稳），所以这里是 push。 */
            LONG_TEST_SHOT.with(|s| {
                s.borrow_mut().push(screen::Shot {
                    x: 0,
                    y: 0,
                    w: 4,
                    h: 10,
                    rgba: rows(4, 10),
                });
            });
            assert!(c.wheel_at(200, 200, -1, false), "向下滚必须被长截图吃掉");
            let down = c.notice.clone().map(|(m, _)| m).unwrap_or_default();
            assert!(
                !down.contains("只能往下拼"),
                "向下滚不该被方向守卫挡掉（实际提示：{down}）"
            );
            assert_eq!(
                c.long_shot.as_ref().map(|l| l.h),
                Some(14),
                "向下滚必须走 long_append：10 行 + (10-6) 行 = 14 行"
            );

            /* 向上（+1）：一行都不许加，且要给「只能往下拼」 */
            let before = c.long_shot.as_ref().map(|l| l.h);
            assert!(c.wheel_at(200, 200, 1, false), "向上滚也要被吃掉（不能穿透去改线宽）");
            let up = c.notice.clone().map(|(m, _)| m).unwrap_or_default();
            assert!(
                up.contains("只能往下拼"),
                "向上滚必须给「只能往下拼」（实际提示：{up}）"
            );
            assert_eq!(
                c.long_shot.as_ref().map(|l| l.h),
                before,
                "向上滚绝不许让长图变长"
            );

            /* 注入点必须被取空（不许脏到同一线程的下一个用例） */
            assert!(
                LONG_TEST_SHOT.with(|s| s.borrow().is_empty()),
                "假帧应已被取走"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= ⑤ 长截图（0.6.13 去闪烁 / 去中间态） ================= */

    /// ⑤-g 重叠检测把**四种真实场景**钉住：正常滚动、大片空白、重复行、滚过头。
    ///
    /// 帧高取 400（真实选区的量级，也是这次新加「至少 24 行」那条下限生效的区间）。
    /// 行内容用 `37×i mod 251`：37 与 251 互质 → 251 行一个周期，
    /// 1200 行窗口里同一个行内容最多出现 5 次，既能造出"重复行"，又不会到处撞。
    #[test]
    fn b4_long_overlap_four_scenes() {
        const W: i32 = 8;
        const F: i32 = 400;
        /* 一行 = 同一个字节铺满 W 个像素（第 2 通道再乘 3，让"同色不同行"也分得开） */
        /* 一行内容 = 两个字节 `(37×i mod 251, i / 251)`。
           **两维都要**：只用 `37×i mod 251` 的话文档 251 行就重复一次，而
           "滚过头"那个场景恰好会被这个周期骗出一段假重叠（实测位移 500 时
           冒出 k=151，正是 `500-249=251` 提供的混叠，测试就是这么红起来的）。
           带上 `i/251` 之后 1200 行里没有两行相同。 */
        let frame_of = |doc: &[(u8, u8)], start: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (W * h * 4) as usize];
            for y in 0..h {
                let (a, b) = doc[(start + y) as usize];
                for x in 0..W {
                    let o = ((y * W + x) * 4) as usize;
                    /* 左半放第一维、右半放第二维：行签名是"按段取均值"，两维都得
                       进 R 通道才分得开。第二维原来是 `i/251`（1 级台阶），落在
                       `ROW_SIG_TOL` 之内 —— 等于根本没进签名，于是「滚过头」那条
                       会被 251 行的周期骗出 k=151（换成容差签名后实测如此）。 */
                    v[o] = if x < W / 2 { a } else { b };
                    v[o + 1] = b;
                    v[o + 2] = 200;
                    v[o + 3] = 255;
                }
            }
            v
        };
        let uniq: Vec<(u8, u8)> = (0..1200)
            /* 第二维放大到 60 级台阶（1200 行只有 0/60/120/180/240 五种取值）：
               必须**明显超过 `ROW_SIG_TOL`**，否则它进了签名也和噪声分不开。 */
            /* 两维都要"随行号敏感"且**互不相关**：251 与 253 都是质数、37/61 与它们
               互质 → 组合周期 251×253 远大于用到的行数。为什么不能只留一维：单维线性
               序列在"整行位"上会撞——实测 `37×95 mod 251 = 1`，"位移 95 行"看起来
               只差 1 级，容差 4 直接放行，于是 `k=285` 顶掉了正确的 `k=380`。
               两维一起比时那一对第二维差 24 级，立刻分开。 */
            .map(|i| {
                (
                    ((i * 37 + 11) % 251) as u8,
                    ((i * 61 + 7) % 253) as u8,
                )
            })
            .collect();

        /* ① 正常滚动：滚了 100 行 → 重叠 = 400 - 100 = 300 */
        let prev = frame_of(&uniq, 0, F);
        let new = frame_of(&uniq, 100, F);
        assert_eq!(
            stack_overlap(&prev, F, &new, F, W, None),
            Some(300),
            "正常滚动：重叠必须正好是 帧高 - 位移"
        );
        /* 这个 k 接出来的新行也必须对得上（不是"数字凑对、内容拼错"） */
        let cur = LongShot {
            px: prev.clone(),
            w: W,
            h: F,
        };
        let ls = long_append(cur, &new, F, 300).ok().expect("有 100 行新内容");
        assert_eq!(ls.h, F + 100);
        /* 尾巴最后一行 = 新帧最后一行（文档行 499） */
        let last = ((ls.h - 1) as usize) * (W as usize) * 4;
        assert_eq!(ls.px[last], uniq[499].0, "尾巴接错了");

        /* ② 大片空白：文档 100..400 是 300 行完全一样的空行。
              上一帧 0..400、这一帧从 250 开始 → 前 150 行都是空白，
              重叠 = 150。空白带里 24..150 每一个 k 都"成立"，
              必须取到真正的 150（少拼 = 页面上少一块空白，多拼 = 内容错位）。 */
        let mut blank = uniq.clone();
        for p in blank.iter_mut().take(400).skip(100) {
            *p = (0x77, 0x77);
        }
        let prev_b = frame_of(&blank, 0, F);
        let new_b = frame_of(&blank, 250, F);
        assert_eq!(
            stack_overlap(&prev_b, F, &new_b, F, W, None),
            Some(150),
            "大片空白：不能停在空白带里任何一个凑巧对齐的 k 上"
        );

        /* ③ 重复行：文档 200..260 是 60 行重复内容（同一段文字 / 表格分隔线），
              真位移 30 行 → 重叠 370。第二候选是 370-251=119 那种混叠，
              必须取大的那个（取小了会把真实新内容当重叠吃掉）。 */
        let mut rep = uniq.clone();
        for p in rep.iter_mut().take(260).skip(200) {
            *p = (0x5A, 0x5A);
        }
        let prev_r = frame_of(&rep, 0, F);
        let new_r = frame_of(&rep, 30, F);
        assert_eq!(
            stack_overlap(&prev_r, F, &new_r, F, W, None),
            Some(370),
            "重复行：真边界不许被混叠点顶掉"
        );

        /* ④ 滚过头：两帧完全不交叠 → None（长截图的物理前提就是每帧必须有重叠） */
        let far = frame_of(&uniq, 500, F);
        assert_eq!(stack_overlap(&prev, F, &far, F, W, None), None, "滚过头必须返回 None");

        /* ④' 只勉强凑上 3 行：那一滚其实滚过头了，3 行的巧合**不算**重叠。
               老实现没有长度下限，会认下这 3 行然后硬拼（中间重复 3 行内容）。 */
        let mut coincide = frame_of(&uniq, 500, F);
        for y in 0..3 {
            let so = ((F - 3 + y) as usize) * (W as usize) * 4;
            let dof = (y as usize) * (W as usize) * 4;
            let row: Vec<u8> = prev[so..so + (W as usize) * 4].to_vec();
            coincide[dof..dof + (W as usize) * 4].copy_from_slice(&row);
        }
        assert_eq!(
            stack_overlap(&prev, F, &coincide, F, W, None),
            None,
            "3 行巧合不许当成重叠（下限 {LONG_MIN_OVERLAP_ROWS} 行的意义）"
        );
    }

    /* ========= ⑤ 长截图 · 抗锯齿容差签名（0.6.16 的根因修复） ========= */

    /// 抗锯齿夹具：`(prev, new, 真值 k)`。
    ///
    /// 造法照抄真机那组数（日志 `[long] accept fh=810 prev_h=810 same_base=0
    /// same_tail=0 k=0 cands=0 why=nooverlap` + 独立于本代码的平移相关分析）：
    /// - `doc` 有 `h + shift` 行，行内容是可辨识的伪随机条带（三通道都变，
    ///   别只押在某一通道上 —— 以后若换签名通道，这些用例仍然成立）；
    /// - `prev = doc[0..h]`、`new = doc[shift..shift + h]` → 真值 `k = h - shift`；
    /// - `new` 里 **5% 的像素被扰动 ±3**（浏览器重渲染带来的抗锯齿 / 子像素 /
    ///   滚动条边缘差异；**clamp 不回绕** —— 抗锯齿是"颜色偏一点"，不是溢出）。
    ///
    /// 种子固定 → 可复现；两个种子分开（`doc_seed` 造内容、`noise_seed` 造扰动），
    /// 这样"同内容不同噪声"和"不同内容"都能造出来。
    fn aa_fixture_s(
        w: i32,
        h: i32,
        shift: i32,
        doc_seed: u32,
        noise_seed: u32,
    ) -> (Vec<u8>, Vec<u8>, i32) {
        /// 线性同余（数值取自 Numerical Recipes）：跨平台可复现，不依赖 rand 依赖
        fn lcg(s: &mut u32) -> u32 {
            *s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (*s >> 16) & 0x7FFF
        }
        let stride = (w as usize) * 4;
        let rows = h + shift;
        let mut seed = doc_seed;
        let mut doc = vec![0u8; (rows as usize) * stride];
        for y in 0..rows {
            for x in 0..w {
                let o = (y as usize) * stride + (x as usize) * 4;
                let v = lcg(&mut seed);
                doc[o] = (v & 0xFF) as u8; /* R：签名只看这一列 */
                doc[o + 1] = ((v >> 3) & 0xFF) as u8; /* G */
                doc[o + 2] = (((v >> 5) ^ (y as u32 * 11)) & 0xFF) as u8; /* B */
                doc[o + 3] = 255;
            }
        }
        let cut = |from: i32| -> Vec<u8> {
            let mut v = vec![0u8; (h as usize) * stride];
            for yy in 0..h as usize {
                let so = (from as usize + yy) * stride;
                v[yy * stride..(yy + 1) * stride].copy_from_slice(&doc[so..so + stride]);
            }
            v
        };
        let prev = cut(0);
        let mut new = cut(shift);
        let mut nseed = noise_seed;
        for yy in 0..h {
            for xx in 0..w {
                if lcg(&mut nseed) % 100 < 5 {
                    let o = (yy as usize) * stride + (xx as usize) * 4;
                    let d = (lcg(&mut nseed) % 7) as i32 - 3; /* −3..=3 */
                    for ch in 0..3 {
                        let val = new[o + ch] as i32 + d;
                        new[o + ch] = val.clamp(0, 255) as u8;
                    }
                }
            }
        }
        (prev, new, h - shift)
    }

    /// 默认夹具（固定两个种子）：`w × h` 帧、位移 `shift` 行、5% 像素 ±3 扰动。
    fn aa_fixture(w: i32, h: i32, shift: i32) -> (Vec<u8>, Vec<u8>, i32) {
        aa_fixture_s(w, h, shift, 0x0BAD_F00D, 0x00C0_FFEE)
    }

    /// ⑤-h **重叠检测必须扛得住"浏览器重渲染"的抗锯齿差异**（长截图最后一处根因）。
    ///
    /// 夹具就是真机那组数：`prev = doc[0..400]`、`new = doc[126..526]` → 真实位移
    /// 126 行、真值 `k = 400 − 126 = 274`；`new` 里 5% 的像素各差 ±3。
    /// 逐字节看过去：95% 的像素相同、5% 不同 —— 而"一行里只要差一个字节这一行就
    /// 算不匹配"，于是 274 行里绝大多数行各差几个字节 → **候选池是空的** →
    /// `None` → 日志 `cands=0 why=nooverlap`。这就是"页面滚了、洞也读到了、
    /// 但永远拼不上"的最终原因。
    ///
    /// 判据：必须解出 `Some((274, 1))` —— `k` 是真实位移，`1` 个候选表示"唯一解"
    /// （上层 `long_accept_frame` 据此才会学这一滚的步进）。
    ///
    /// ⚠️ **短路验证（改坏哪一句 → 这条立刻红）**：
    /// ① `ROW_SIG_TOL` 改成 0（= 回到逐字节等价）→ 红，`cands=0`；
    /// ② `row_sig` 换回老的逐字节哈希（FNV）→ 红；
    /// ③ `overlap_candidates` / 第 ⑤ 步里的 `row_sig_close`、`row_sig_equal`
    ///    换回 `!=` / 逐字节 `memcmp` → 红。
    /// 这三条就是真机症状的可执行复现，别"顺手简化"掉。
    #[test]
    fn b4_long_overlap_survives_antialiasing_rerender() {
        const W: i32 = 64;
        const H: i32 = 400;
        const SHIFT: i32 = 126;
        let (prev, new, truth) = aa_fixture(W, H, SHIFT);
        assert_eq!(truth, 274, "前置：真值 k = 帧高 400 − 位移 126");
        assert_eq!(
            stack_overlap_ex(&prev, H, &new, H, W, None),
            Some((274, 1)),
            "抗锯齿下必须解出真实位移，且是唯一候选（改坏容差这条必红）"
        );
        /* 薄壳同口径：生产只走 `_ex`，这里顺手钉住薄壳没走岔 */
        assert_eq!(stack_overlap(&prev, H, &new, H, W, None), Some(274));
    }

    /// ⑤-h2 **为什么必须换尺子**：同一份抗锯齿夹具上，逐字节比较在真实对齐处
    /// **几乎每一行都不等**，容差签名**每一行都过**。
    ///
    /// 这条用例本身是绿的，它证明的是"老实现必然 cands=0"，所以它是上一条用例的
    /// 诊断书：上一条红的时候，看这条就知道红的是"逐字节 vs 容差"这一层，
    /// 而不是别的地方。
    #[test]
    fn b4_long_antialiasing_defeats_byte_exact_rows() {
        const W: i32 = 64;
        const H: i32 = 400;
        const SHIFT: i32 = 126;
        const K: i32 = H - SHIFT; /* = 274，真值重叠 */
        let (prev, new, _truth) = aa_fixture(W, H, SHIFT);
        let stride = (W as usize) * 4;
        let mut byte_diff_rows = 0;
        let mut sig_ok_rows = 0;
        for d in 0..K {
            let n = (d as usize) * stride;
            let p = ((SHIFT + d) as usize) * stride; /* prev 的尾部 K 行从第 SHIFT 行起 */
            if prev[p..p + stride] != new[n..n + stride] {
                byte_diff_rows += 1;
            }
            if row_sig_equal(&new, d, &prev, SHIFT + d, W) {
                sig_ok_rows += 1;
            }
        }
        assert!(
            byte_diff_rows * 10 >= K * 9,
            "前置失败：逐字节比较应当几乎每行都不等（实测 {byte_diff_rows}/{K} 行）—— \
             这正是老实现 cands=0 的成因"
        );
        assert_eq!(
            sig_ok_rows, K,
            "容差签名必须在真实对齐上**全部**通过（少一行就说明 ROW_SIG_TOL 不够）"
        );
    }

    /// ⑤-h3 **容差不能把什么都匹配上**：两段毫不相干的内容必须返回 `None`。
    ///
    /// 用两份不同种子的"文档"（内容不同、尺寸相同）+ 同样的 5% 扰动：
    /// 8 段 × 8 bit 的签名下，24 行以上全线落在容差内的概率可以忽略。
    /// 再补一条"同一篇文档但滚过头 500 行"的：物理上不重叠，同样必须 `None`。
    #[test]
    fn b4_long_overlap_rejects_unrelated_content_under_tolerance() {
        const W: i32 = 64;
        const H: i32 = 400;
        let (doc_a, _, _) = aa_fixture_s(W, H, 0, 0x1111_2222, 0x5555_6666);
        let (doc_b, _, _) = aa_fixture_s(W, H, 0, 0x9999_AAAA, 0x7777_8888);
        assert_ne!(doc_a, doc_b, "前置：两份内容必须不同");
        assert_eq!(
            stack_overlap_ex(&doc_a, H, &doc_b, H, W, None),
            None,
            "不相干的内容不许被容差凑出一个解"
        );
        /* 同一篇文档、滚过头 500 行（远超一帧高 400）→ 没有任何重叠 */
        let (prev, far, _) = aa_fixture(W, H, 500);
        assert_eq!(
            stack_overlap_ex(&prev, H, &far, H, W, None),
            None,
            "滚过头必须 None（容差不许把不相邻的行拼起来）"
        );
    }

    /// ⑤-h4 **"整帧没动"的守卫仍然生效，而且容差让它更松**（故意接受的取舍）。
    ///
    /// ① 同一帧喂两次 → `Some((H, 0))`（`add == 0`，上层报"画面没有变化"）；
    /// ② **重渲染过的同一屏**（5% 像素 ±3）→ 也判 `Some((H, 0))`。
    ///    老实现（逐字节）会把 ② 当成"滚了"，于是"到底"那一刻看不见、还会挑出
    ///    一个"步进≈期望"的假解；容差下判"没动"更安全，见 `stack_overlap_ex` ①。
    #[test]
    fn b4_long_identical_frame_still_wins_over_tolerance() {
        const W: i32 = 64;
        const H: i32 = 400;
        let (prev, _, _) = aa_fixture(W, H, 0);
        assert_eq!(
            stack_overlap_ex(&prev, H, &prev, H, W, None),
            Some((H, 0)),
            "同一帧两次必须是『整帧重叠 + 0 个候选』（→ add==0 → 报没动静）"
        );
        /* 同内容、只差噪声（noise_seed 不同）：逐字节判"变了"，签名判"在容差内" */
        let (_, renoised, _) = aa_fixture_s(W, H, 0, 0x0BAD_F00D, 0xDEAD_BEEF);
        assert_ne!(prev, renoised, "前置：重渲染后逐字节必须不同");
        assert_eq!(
            stack_overlap_ex(&prev, H, &renoised, H, W, None),
            Some((H, 0)),
            "重渲染过的同一屏要判『没动』（宁可少拼一格，也不伪造重复带）"
        );
    }

    /// ⑤-h5 行签名本身：8 段、段内通道均值、余数并入最后一段、`w<8` 的空段、
    /// 容差边界（差 6 过 / 差 7 不过）。这些细节是 `ROW_SIG_TOL` 能被信任的前提。
    #[test]
    fn b4_row_sig_is_a_segmented_channel_mean() {
        let seg = |s: u64, i: u32| ((s >> (i * 8)) & 0xFF) as u8;
        /* W=8：一段正好一个像素 → 签名 = 8 个 R 值原样打包（G/B 不参与） */
        let vals8 = [11u8, 22, 33, 44, 55, 66, 77, 88];
        let mut row8 = vec![0u8; 8 * 4];
        for (i, v) in vals8.iter().enumerate() {
            row8[i * 4] = *v;
            row8[i * 4 + 1] = 200; /* G 故意给大值：证明签名只看 R */
            row8[i * 4 + 3] = 255;
        }
        let sig8 = row_sig(&row8, 0, 8);
        for i in 0..ROW_SIG_SEG as u32 {
            assert_eq!(seg(sig8, i), vals8[i as usize], "W=8 第 {i} 段");
        }
        /* W=4（既有夹具的宽度）：8 段切 4 个像素，整数除法会让一半段落成空段。
           **空段不许留 0**（那会让所有窄行的签名都变成常量、容差比较对什么都点头），
           所以实现里每段强制至少 1 像素 —— 窄行的若干段会重复采样同一个像素。 */
        let vals4 = [11u8, 22, 33, 44];
        let mut row4 = vec![0u8; 4 * 4];
        for (i, v) in vals4.iter().enumerate() {
            row4[i * 4] = *v;
            row4[i * 4 + 3] = 255;
        }
        let sig4 = row_sig(&row4, 0, 4);
        assert_eq!(
            (seg(sig4, 0), seg(sig4, 1), seg(sig4, 2), seg(sig4, 3)),
            (11, 11, 22, 22),
            "W=4 的前半段：每段至少 1 像素（窄行重复采样，不许出现 0 空段）"
        );
        assert_eq!(
            (seg(sig4, 4), seg(sig4, 5), seg(sig4, 6), seg(sig4, 7)),
            (33, 33, 44, 44),
            "W=4 的后半段"
        );
        /* W=9：9/8 有余数 → 余下的列并入**最后**一段（x=7、x=8 两个像素取均值） */
        let mut row9 = vec![0u8; 9 * 4];
        for x in 0..9usize {
            row9[x * 4] = ((x as u8) + 1) * 10;
            row9[x * 4 + 3] = 255;
        }
        let sig9 = row_sig(&row9, 0, 9);
        assert_eq!(seg(sig9, 0), 10, "W=9 第 0 段 = 像素 0");
        assert_eq!(
            seg(sig9, 7),
            85,
            "W=9 第 7 段吃下余列：像素 7(80) 与 8(90) 的均值 = 85"
        );
        /* 容差边界：每段差正好 ROW_SIG_TOL 通过，差 TOL+1 拒绝 */
        let rows_at = |add: u8| -> Vec<u8> {
            let mut v = vec![0u8; 8 * 4];
            for (i, base) in vals8.iter().enumerate() {
                v[i * 4] = base.saturating_add(add);
                v[i * 4 + 3] = 255;
            }
            v
        };
        let tol = ROW_SIG_TOL as u8;
        assert!(
            row_sig_equal(&row8, 0, &rows_at(tol), 0, 8),
            "每段差 {tol} = 容差上限，必须通过"
        );
        assert!(
            !row_sig_equal(&row8, 0, &rows_at(tol + 1), 0, 8),
            "每段差 {} 超限，必须拒绝（容差是闭区间 [0, {tol}]）",
            tol + 1
        );
        /* 越界不许 panic（降级成"这行谁都不像"） */
        assert_eq!(row_sig(&row8, 5, 8), 0, "越界的行返回 0，不许 panic");
        assert_eq!(row_sig(&row8, 0, 0), 0, "w=0 返回 0，不许 panic");
    }

    /// ⑤-g' **软过滤 + 最接近期望步进**：一格滚轮的位移物理上有界（20~400 行），
    /// 所以先把步进越界的候选滤掉，再在留下的候选里取"步进最接近期望值"的那个
    /// （期望值 = 上一滚学到的，没有就用 `LONG_DEFAULT_STEP_ROWS` = 100）。
    ///
    /// ⚠️ **这条锁的是取舍，不是"正确拼法"**：像素周期自相似的内容上，多个位移
    /// 都能让整段像素逐字节对上，算法只能按"哪个更像一格滚轮"来挑。
    /// 这里两个情形分开钉：
    /// ① 真实位移 20 行（小于下限 20 的边界）→ 软过滤会把它滤掉，靠"退回全部候选"
    ///    仍要能解出来（**不许因为过滤而丢帧**）；
    /// ② 真实位移 200 行 + 周期 180 → 候选 `{20, 200, 380}`（步进 `{380, 200, 20}`）：
    ///    - 有历史步进 `Some(200)` → 精确取 k=200（h=600，零误差）；
    ///    - 首滚 `None`（默认 100）→ 取步进 20 的 k=380（h=420，**比实际少 180 行 =
    ///      一个周期**）。这是"首滚只能猜"的固有属性，锁住它是为了让以后调默认值的人
    ///      立刻看到影响面，不是宣称它正确。
    #[test]
    fn b4_long_takes_the_step_closest_to_expected() {
        const W: i32 = 8;
        const F: i32 = 400;
        let frame_of = |doc: &[(u8, u8)], start: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (W * h * 4) as usize];
            for y in 0..h {
                let (a, b) = doc[(start + y) as usize];
                for x in 0..W {
                    let o = ((y * W + x) * 4) as usize;
                    /* 左半第一维、右半第二维：行签名是"8 段取均值"，两维都得进 R 通道
                       才分得开；只用第一维时"位移 95 行"恰好只差 1 级（37×95≡1 mod 251），
                       容差 4 会放行 → 候选被假解顶掉。 */
                    v[o] = if x < W / 2 { a } else { b };
                    v[o + 1] = b;
                    v[o + 2] = 200;
                    v[o + 3] = 255;
                }
            }
            v
        };

        /* ① 位移 20 行：步进正好卡在 `LONG_MIN_STEP_ROWS` 的边界上（20 ≥ 20，
              不该被滤掉）。唯一内容 → 只有一个候选 k=380。 */
        let uniq: Vec<(u8, u8)> = (0..1200)
            /* 第二维换成周期 253 的独立序列（理由同 `four_scenes` 里那段：单维线性
               序列在整行位上会撞出"只差 1 级"的假对齐）。 */
            .map(|i| {
                (
                    ((i * 37 + 11) % 251) as u8,
                    ((i * 61 + 7) % 253) as u8,
                )
            })
            .collect();
        let prev = frame_of(&uniq, 0, F);
        let tiny = frame_of(&uniq, 20, F);
        assert_eq!(
            stack_overlap(&prev, F, &tiny, F, W, None),
            Some(380),
            "边界位移 20 行：必须解出来（过滤不能把合法步进也滤掉）"
        );

        /* ② 周期 180 + 真实位移 200。候选 = {20, 200, 380}（k=20 低于 lo 被排除），
              步进 = {380, 200, 20}。
              ⚠️ 第二维必须**常数**：带上 `i/180` 就把周期掐断了，那样只剩一个解，
              用例会退化成"什么也没测到"（第一版就是这么写错的）。 */
        let cyc: Vec<(u8, u8)> = (0..1200)
            .map(|i| ((((i % 180) * 13) % 251) as u8, 0u8))
            .collect();
        let prev_c = frame_of(&cyc, 0, F);
        let new_c = frame_of(&cyc, 200, F);

        /* ②-a 学过步进 200 → 必须取与它一致的那个解 */
        assert_eq!(
            stack_overlap(&prev_c, F, &new_c, F, W, Some(200)),
            Some(200),
            "有历史步进时必须取与它一致的那个解（k=200）"
        );
        let cur = LongShot {
            px: prev_c.clone(),
            w: W,
            h: F,
        };
        let h_learned = long_append(cur.clone(), &new_c, F, 200).ok().expect("历史步进解").h;
        assert_eq!(h_learned, F + 200, "有历史步进时零误差：400 + 200 = 600");

        /* ②-b 首滚（无历史）：默认 100 与真实 200 差得更远，会挑到步进 20 的 k=380 */
        assert_eq!(
            stack_overlap(&prev_c, F, &new_c, F, W, None),
            Some(380),
            "首滚的默认步进是猜测；改 LONG_DEFAULT_STEP_ROWS 必须同步复核这条"
        );
        let h_first = long_append(cur, &new_c, F, 380).ok().expect("首滚解").h;
        assert_eq!(
            h_first,
            F + 20,
            "首滚会少拼 180 行（正好一个周期）—— 图比实际短，这是已声明的取舍"
        );
    }

    /// ⑤-g2 **周期内容的多解，靠“学到的步进”收敛**（QA 的 H6 探针原样复现）。
    ///
    /// 探针数据：周期 100 行、`prev = doc[0..400]`、`new = doc[260..660]`（真位移 260）。
    /// 合法候选是 `{40, 140, 240, 340}`（都满足 `400-k ≡ 260 (mod 100)`），
    /// 也就是说**光看像素**根本无法区分“这一滚走了 60 / 160 / 260 / 360”。
    /// 老实现取最大 340 → 只追加 60 行 → **200 行真实内容永久丢失**，且下一帧边界
    /// 仍然自洽、永远修不回来（owner 那条「中间显示有时候不正确」）。
    ///
    /// 三个 `expected` 各钉一种命运：
    /// ① `Some(260)`（上一滚学过）→ 精确挑中 140，接完 660 行，**0 丢**；
    /// ② `Some(100)`（学的值和这一滚差 160）→ **仍然给一个解**（k=340，步进 60）。
    ///    这就是"永不拒绝"的口径：车轮已经投出去了、页面已经滚过去，此时返回 `None`
    ///    只会让 `long_shot` 落在现实后面，把这一滚的位移记到下一滚头上（照样丢）；
    ///    而且"学到步进"只能来自成功的拼接，首滚一拒就永远学不到（死循环）。
    /// ③ `None`（本场首滚）→ 同样落到 340。
    ///    这三个解都**不是"正确拼法"**，是"像素上唯一可得的自洽解"：缺的那 200 行与
    ///    已有段逐字节相同，现象是"图比实际短一截"，不是乱码。
    #[test]
    fn b4_long_periodic_ambiguity_uses_the_learned_step() {
        const W: i32 = 8;
        const F: i32 = 400;
        let frame_of = |doc: &[(u8, u8)], start: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (W * h * 4) as usize];
            for y in 0..h {
                let (a, b) = doc[(start + y) as usize];
                for x in 0..W {
                    let o = ((y * W + x) * 4) as usize;
                    /* 左半第一维、右半第二维：行签名是"8 段取均值"，两维都得进 R 通道
                       才分得开；只用第一维时"位移 95 行"恰好只差 1 级（37×95≡1 mod 251），
                       容差 4 会放行 → 候选被假解顶掉。 */
                    v[o] = if x < W / 2 { a } else { b };
                    v[o + 1] = b;
                    v[o + 2] = 200;
                    v[o + 3] = 255;
                }
            }
            v
        };
        /* 周期正好 100 行（第二维必须常数，见 `b4_long_prior_prefers_a_plausible_step`
           里那条坑：多一维就把周期掐断了） */
        let cyc: Vec<(u8, u8)> = (0..1400)
            .map(|i| ((((i % 100) * 7) % 251) as u8, 0u8))
            .collect();
        let prev = frame_of(&cyc, 0, F);
        let new = frame_of(&cyc, 260, F);

        /* ① 学过 260 → 精确命中 k=140 */
        assert_eq!(
            stack_overlap(&prev, F, &new, F, W, Some(260)),
            Some(140),
            "有历史步进时必须挑中真解 140（而不是最大的 340）"
        );
        let cur = LongShot {
            px: prev.clone(),
            w: W,
            h: F,
        };
        let ls = long_append(cur, &new, F, 140).ok().expect("真解必须接得上");
        assert_eq!(ls.h, F + 260, "接完必须是 400 + 260 = 660 行（老实现只有 460）");

        /* ② 学到的值和这一滚差得远 → **仍然给一个解**（永不拒绝），
              给的是"最接近期望"的那个自洽解（步进 60 = k 340） */
        assert_eq!(
            stack_overlap(&prev, F, &new, F, W, Some(100)),
            Some(340),
            "永不拒绝：差得远也要给解，否则会话会落在现实后面 + 永远学不到步进"
        );

        /* ③ 没有历史（本场首滚）→ 已知残留：默认档挑到 340 */
        let first = stack_overlap(&prev, F, &new, F, W, None);
        assert_eq!(first, Some(340), "无历史时只能按默认 100 挑，会挑到 340（残留）");
        assert_eq!(
            F - first.unwrap(),
            60,
            "它的隐含步进是 60 —— 少拼 200 行，这是写进交付说明的已知残留"
        );
    }

    /// ⑤-g4 **整帧相同 → 绝不拼**（规格变更：v2 早期版本这条断言是反的）。
    ///
    /// 场景：竖直像素周期整除滚动步长（空网格行距 20、一格滚 100 = 5 个周期，
    /// 横格纸同理）→ 抓到的帧与长图尾部**逐字节相同**。
    ///
    /// ⚠️ 这**不是**"能修好的 bug"，是**不可判定**：「页面没滚」与「滚了整数个周期」
    /// 在像素上完全等价。两条路的代价不对称：
    /// - 判"滚了"（照拼）：**每个用户每次长截图最后都会滚到底**，到底后每滚一次就
    ///   伪造 100 行重复带、永远报不出"到底" —— 伪造内容且不可恢复；
    /// - 判"没滚"（不拼）：只有"竖直像素周期整除步长"的少数页面上，长截图不可用。
    ///
    /// 所以选后者（主理人 0.6.13 定案 A）。这条用例锁的是**取舍**，不是"正确拼法"；
    /// 它当初曾按"空网格可用优先"写成 `Some(300)`／`h=500`，现在是**规格变更**，
    /// 不是修 bug —— 后来人别把它当回归改回去。
    #[test]
    fn b4_long_identical_frame_is_never_stitched() {
        const W: i32 = 8;
        const F: i32 = 400;
        let frame_of = |doc: &[(u8, u8)], start: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (W * h * 4) as usize];
            for y in 0..h {
                let (a, b) = doc[(start + y) as usize];
                for x in 0..W {
                    let o = ((y * W + x) * 4) as usize;
                    /* 左半第一维、右半第二维：行签名是"8 段取均值"，两维都得进 R 通道
                       才分得开；只用第一维时"位移 95 行"恰好只差 1 级（37×95≡1 mod 251），
                       容差 4 会放行 → 候选被假解顶掉。 */
                    v[o] = if x < W / 2 { a } else { b };
                    v[o + 1] = b;
                    v[o + 2] = 200;
                    v[o + 3] = 255;
                }
            }
            v
        };
        /* 空网格：每 20 行重复一次；一格滚 100 行 = 5 个周期 → 整帧与尾部逐字节相同 */
        let grid: Vec<(u8, u8)> = (0..1400)
            .map(|i| ((((i % 20) * 11) % 251) as u8, 0u8))
            .collect();
        let prev = frame_of(&grid, 0, F);
        let new = frame_of(&grid, 100, F);

        /* 前置：这个夹具确实是"整帧相同"，否则用例测的不是它想测的东西 */
        assert!(
            prev == new,
            "前置失败：位移 100 必须是周期 20 的整数倍，整帧完全相同"
        );

        assert_eq!(
            stack_overlap(&prev, F, &new, F, W, None),
            Some(F),
            "整帧相同只能返回整帧重叠（→ add==0 → 上层报\"画面没有变化\"）"
        );
        let cur = LongShot {
            px: prev,
            w: W,
            h: F,
        };
        assert!(
            long_append(cur, &new, F, F).is_err(),
            "add==0 必须拒绝，绝不许伪造重复带"
        );
    }

    /// ⑤-g5 **步进只从"可信"的帧学**：唯一候选 **且** 步进落在 `[20, 400]`。
    ///
    /// 两个前提缺一不可，否则学到的东西会反噬"取最接近期望"：
    /// - 多解时挑出来的那个可能只是"最像 100"的错解，学进去会把期望值带偏，
    ///   周期内容上会一路错到底；
    /// - "退回全部候选"那条路上，唯一解也可能是 `step < 20` 的巧合（同一行凑巧对上），
    ///   学它等于把物理上不可能的值当先验。
    #[test]
    fn b4_long_learns_the_step_only_when_trustworthy() {
        /* 一行内容由行号唯一决定（11 与 256 互质 → 40 行内不重复） */
        let rows = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (4 * h * 4) as usize];
            for y in 0..h {
                for x in 0..4 {
                    let o = ((y * 4 + x) * 4) as usize;
                    /* 行值 = `(from+y)*37+11 mod 251`：251 是质数、37 与它互质 →
                       周期 251 行（远超本用例的 40 行），且**任意两行至少差 8 级**，
                       比 `ROW_SIG_TOL = 6` 大一档，所以"行号偏一行"一定判不匹配。
                       为什么不用线性值（y、11y、37y 都试过）：对 256 取模会周期回绕，
                       40 行内就能撞出若干个"差 ≤6"的假对齐 → 候选不唯一（步进学不到）、
                       "无重叠"也会凑出假解。 */
                    /* **每个像素段用不同系数**：只要有一段差超过 `ROW_SIG_TOL`，整行就
                       判不匹配，于是"整行位"的算术巧合（比如 `37×14 ≡ 16`，恰好落进
                       "差 20"的容差里，凑出 k=26 的假重叠）会被其它段立刻打散。
                       单值整行同色只适用于"只关心相等/不等"的老夹具。 */
                    v[o] = (((from + y) * (1 + x * 61) + 11) % 251) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.enter_long();
            c.long_rect = [0, 0, 4, 40];
            c.long_step = None;

            /* ① 唯一候选 + 步进 20（边界内）→ 学 */
            c.long_shot = Some(LongShot {
                px: rows(0, 40),
                w: 4,
                h: 40,
            });
            assert!(c.long_accept_frame(&rows(20, 40), 40), "k=20，必须接上");
            assert_eq!(c.long_step, Some(20), "唯一候选 + 步进 20 → 必须学到 20");

            /* ② 唯一候选但步进 10（低于下限）→ 不学（保持上一次的值） */
            c.long_step = None;
            c.long_shot = Some(LongShot {
                px: rows(0, 40),
                w: 4,
                h: 40,
            });
            assert!(c.long_accept_frame(&rows(10, 40), 40), "k=30（步进 10）也要能接上");
            assert_eq!(c.long_step, None, "步进 10 < 20 → 不许学（那是巧合档）");

            /* ③ 多解 → 不学。周期 10 行、位移 5 行：合法候选 k ≡ 35 (mod 10)
                  → {25, 35} 两个，步进 {15, 5} 都被下限滤掉 → 走"退回全部候选"。
                  注意**不能**用"整片同色"造这个场景：整帧相同会在最前面就被
                  守卫拦下（不拼），根本走不到学习那一步。 */
            c.long_step = None;
            let cyc: Vec<(u8, u8)> = (0..200)
                .map(|i| ((((i % 10) * 13) % 251) as u8, 0u8))
                .collect();
            let mut prev_px = vec![0u8; (4 * 40 * 4) as usize];
            let mut new_px = vec![0u8; (4 * 40 * 4) as usize];
            for y in 0..40usize {
                let (pa, pb) = cyc[y];
                let (na, nb) = cyc[y + 5];
                for x in 0..4usize {
                    let o = (y * 4 + x) * 4;
                    prev_px[o] = pa;
                    prev_px[o + 1] = pb;
                    prev_px[o + 3] = 255;
                    new_px[o] = na;
                    new_px[o + 1] = nb;
                    new_px[o + 3] = 255;
                }
            }
            assert!(prev_px != new_px, "前置：位移 5 行不是周期的整数倍，整帧不同");
            c.long_shot = Some(LongShot {
                px: prev_px,
                w: 4,
                h: 40,
            });
            assert!(c.long_accept_frame(&new_px, 40), "多解也要给一个解（永不拒绝）");
            assert_eq!(c.long_step, None, "多解（2 个候选）→ 不许学步进");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-l **接帧失败的每一条路径都必须把累计长图原样放回**。
    ///
    /// `long_accept_frame` 为了省内存改成 `take()` 拿走 `long_shot` 的所有权；
    /// 一旦某条失败路径忘了放回，用户滚了 30 屏的结果就凭空消失（而且是静默的）。
    /// 这里把两条失败路径都喂一遍，逐字节比对“失败前后完全一样”。
    #[test]
    fn b4_long_failed_stitch_keeps_the_accumulated_image() {
        let rows = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (4 * h * 4) as usize];
            for y in 0..h {
                for x in 0..4 {
                    let o = ((y * 4 + x) * 4) as usize;
                    /* 行值 = `(from+y)*37+11 mod 251`：251 是质数、37 与它互质 →
                       周期 251 行（远超本用例的 40 行），且**任意两行至少差 8 级**，
                       比 `ROW_SIG_TOL = 6` 大一档，所以"行号偏一行"一定判不匹配。
                       为什么不用线性值（y、11y、37y 都试过）：对 256 取模会周期回绕，
                       40 行内就能撞出若干个"差 ≤6"的假对齐 → 候选不唯一（步进学不到）、
                       "无重叠"也会凑出假解。 */
                    /* **每个像素段用不同系数**：只要有一段差超过 `ROW_SIG_TOL`，整行就
                       判不匹配，于是"整行位"的算术巧合（比如 `37×14 ≡ 16`，恰好落进
                       "差 20"的容差里，凑出 k=26 的假重叠）会被其它段立刻打散。
                       单值整行同色只适用于"只关心相等/不等"的老夹具。 */
                    v[o] = (((from + y) * (1 + x * 61) + 11) % 251) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.enter_long();
            c.long_shot = Some(LongShot {
                px: rows(0, 40),
                w: 4,
                h: 40,
            });
            c.long_rect = [0, 0, 4, 40];
            let snap = c.long_shot.clone().expect("前置：有累计长图");
            let before_h = snap.h;
            let before_px = snap.px.clone();

            /* ① 完全没有重叠（滚过头）→ 拒绝，且长图逐字节不变 */
            assert!(!c.long_accept_frame(&rows(900, 40), 40), "无重叠必须拒绝");
            let now = c.long_shot.clone().expect("失败后长图不许消失");
            assert_eq!(now.h, before_h, "失败后高度不许变");
            assert!(now.px == before_px, "失败后像素不许变");

            /* ② 与上一帧一模一样（到底了）→ `long_append` 以 add==0 拒绝，
                  同样必须原样放回 */
            assert!(!c.long_accept_frame(&rows(0, 40), 40), "没滚动必须拒绝");
            let now2 = c.long_shot.clone().expect("失败后长图不许消失");
            assert_eq!(now2.h, before_h, "失败后高度不许变");
            assert!(now2.px == before_px, "失败后像素不许变");
            /* 顺带钉住“整帧没动”那条守卫：它必须返回整帧重叠，否则会把上一帧
               的尾巴再追加一遍（屏幕上就是每滚一次多一条重复带） */
            assert_eq!(
                stack_overlap(&before_px, before_h, &rows(0, 40), 40, 4, None),
                Some(40),
                "整帧相同时重叠必须是整帧"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-h 取样矩形**高度**被夹短时必须拒绝（0.6.12 只校验了宽度）。
    ///
    /// 症状：选区贴着屏幕底边进长截图，抓帧比取样矩形矮一截，硬拼 →
    /// 之后每一帧都错位（中间那段内容看起来"跳了一下"）。
    #[test]
    fn b4_long_rejects_a_clipped_capture_rect() {
        let rows = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (4 * h * 4) as usize];
            for y in 0..h {
                for x in 0..4 {
                    let o = ((y * 4 + x) * 4) as usize;
                    v[o] = ((from + y) * 7) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.enter_long();
            c.long_shot = Some(LongShot {
                px: rows(0, 10),
                w: 4,
                h: 10,
            });
            /* 取样矩形 10 行高，但抓帧只有 8 行（贴到屏幕边了） */
            c.long_rect = [0, 0, 4, 10];
            LONG_TEST_SHOT.with(|s| {
                s.borrow_mut().push(screen::Shot {
                    x: 0,
                    y: 0,
                    w: 4,
                    h: 8,
                    rgba: rows(4, 8),
                });
            });
            assert!(c.wheel_at(200, 200, -1, false), "滚轮仍归长截图消费");
            let msg = c.notice.clone().map(|(m, _)| m).unwrap_or_default();
            assert!(
                msg.contains("贴到屏幕边"),
                "高度被夹短必须明确拒绝（实际提示：{msg}）"
            );
            assert_eq!(
                c.long_shot.as_ref().map(|l| l.h),
                Some(10),
                "拒绝时长图一个字都不许动"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-i **打洞 → 复原**：洞必须是"选区 **BGRA 四字节全 0**、别处一个字节都不动"，
    /// 复原之后整块缓冲必须和打洞前**逐字节相同**。
    ///
    /// 这条钉两条最危险的不变量：
    /// ① 打洞之后任何一条失败路径忘了 `render()`，用户屏幕上就会留一块
    ///    "透出桌面"的洞 —— 那比闪烁严重得多；
    /// ② **洞内 RGB 也必须归 0**（0.6.14 真机修复）。ULW 是**预乘 alpha** 合成
    ///    （`dst = src + dst*(1-a)`）：只清 alpha 的话 `dst = src + dst`，
    ///    原像素被原样加上去 —— 网页白底就是一片白（owner 原话
    ///    「长截图在滚动的时候会变白」）。所以"洞内 alpha=0"这条旧断言**不够**，
    ///    这里锁死四个字节全 0，并逐条核对洞外相邻像素的 RGB 也没被碰过。
    #[test]
    fn b4_long_hole_opens_and_restores_exactly() {
        unsafe {
            let (mut c, bmp) = mk_ctx(300, 200, Palette::dark());
            c.sel = Some([40, 30, 60, 40]);
            c.areas = vec![[40, 30, 60, 40]];
            /* 真机上 `base` / `dim` 的 alpha 恒为 255（见 `run` 里 `base[o+3] = 255`），
               `mk_ctx` 造的是全 0 缓冲 —— 补上才和真机等价，否则"复原"根本没得比。 */
            for p in c.base.chunks_exact_mut(4) {
                p[3] = 255;
            }
            for p in c.dim.chunks_exact_mut(4) {
                p[3] = 255;
            }
            c.long_rect = [40, 30, 60, 40];
            c.render();
            let before: Vec<u8> =
                std::slice::from_raw_parts(c.bits, (300 * 200 * 4) as usize).to_vec();
            /* 取一格像素的 BGRA 四个字节（不是只看 alpha —— 本次修复的正是 RGB） */
            let px_at = |c: &Ctx, x: i32, y: i32| -> [u8; 4] {
                let px = std::slice::from_raw_parts(c.bits, (300 * 200 * 4) as usize);
                let o = ((y as usize) * 300 + x as usize) * 4;
                [px[o], px[o + 1], px[o + 2], px[o + 3]]
            };
            /* 前置：正常渲染之后整块画布是不透明的（否则下面"洞里全 0"没意义） */
            assert_eq!(px_at(&c, 45, 35)[3], 255, "洞内本来该是不透明的");

            c.long_hole_open();
            /* ★ 洞内四个字节**全 0**：BGRA 全零才是预乘意义下的"完全透明" */
            assert_eq!(
                px_at(&c, 45, 35),
                [0, 0, 0, 0],
                "洞内四字节必须全 0（只清 alpha 会被预乘合成加回原色 → 白块）"
            );
            assert_eq!(px_at(&c, 99, 69), [0, 0, 0, 0], "洞的右下角也要四字节全 0");
            assert_eq!(px_at(&c, 40, 30), [0, 0, 0, 0], "洞的左上角第一格也要全 0");
            /* 洞外相邻一格：alpha 还是 255，且 **RGB 一个都没改**（打洞不许溢出） */
            for (x, y, why) in [
                (39i32, 35i32, "洞左边界外一个像素"),
                (45, 29, "洞上边界外一个像素"),
                (100, 35, "洞右边界外一个像素"),
                (45, 70, "洞下边界外一个像素"),
            ] {
                let p = px_at(&c, x, y);
                assert_eq!(p[3], 255, "{why} 的 alpha 不许动");
                let b = &before[((y as usize) * 300 + x as usize) * 4..][..4];
                assert_eq!(p, [b[0], b[1], b[2], 255], "{why} 的 RGB 一个字节都不许改");
            }

            c.long_hole_close();
            let after: Vec<u8> =
                std::slice::from_raw_parts(c.bits, (300 * 200 * 4) as usize).to_vec();
            assert!(after == before, "复原必须与打洞前逐字节相同（否则屏幕上留残影/洞）");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= 0.6.15：长截图三个真机根因的钉子 =================

       三个根因各一条（外加一条"洞的状态生命周期"）：
       · 根因 2：放大镜/窗口高亮框画在洞里 → 进帧、把"变没变"判成永远变；
       · 根因 3：`render()` 从 `base` / `dim` 整块重画 → 洞被填掉，抓帧抓到自己；
       · 根因 3 的收尾：`long_hole_close()` 必须把洞的**状态**也摘掉。
       （根因 1 = 注入前挂 `WS_EX_TRANSPARENT` 让滚轮落空，那是 `long_scroll_target`
       里删掉的一整套 Win32 调用 —— 单测碰不了真注入，只能在注释与交付报告里说明。） */

    /// 长截图期间**不许画放大镜、也不许画窗口高亮框**（0.6.15 根因 2）。
    ///
    /// 为什么这两件必须一起钉：放大镜画在光标处、高亮框画在窗口矩形上，注入滚轮又把
    /// 光标搬到选区中心 —— 两者都必然落进洞里、必然进抓帧。它们一变，
    /// `long_grab_changed` 就判"页面滚了"（兜底路径永远不触发，长图却一行没长）；
    /// 拼上去则是一块放大的糊图 / 一条 2px 强调色边。
    #[test]
    fn b4_long_loupe_and_win_hit_are_off_during_long_mode() {
        unsafe {
            let (mut c, bmp) = mk_ctx(300, 200, Palette::dark());
            c.mouse = Some((150, 100));

            /* 对照组：不在长截图里 → 放大镜必须出现。
               没有这一组的话，下面那两个 `None` 可能来自任何别的原因（画布尺寸、
               `over_ui`、`editor`…），断言就变成了"永远为真"的假钉子。 */
            assert!(!c.long_on, "前置：默认不在长截图模式");
            assert!(
                c.loupe_rect().is_some(),
                "对照组：不在长截图里时，放大镜必须出现"
            );

            c.long_on = true;
            assert_eq!(
                c.loupe_rect(),
                None,
                "长截图期间不许画放大镜：它落在洞里，会污染抓帧、也会拼进长图"
            );
            /* 高亮框同理。这条在 `long_on` 下是**确定性**的：门禁在 `pick_window_hwnd`
               之前就返回了，不会去问这台机器上 (150,100) 到底是谁的窗口。 */
            assert_eq!(
                c.hover_window(150, 100),
                None,
                "长截图期间不许画窗口高亮框（同样会进帧）"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// `punch_hole` 只清**指定的那个矩形**，且矩形内**四字节全 0**（逐字节验）。
    ///
    /// 这条钉的是"打洞"这个动作的几何精度：
    /// · 清小了 → 抓帧带进我们自己的边框/把手，长图边缘出现蓝边；
    /// · 清大了 → 选区外的压暗层一起透出来，屏幕上像捅了个窟窿；
    /// · 只清 alpha → `dst = src + dst`，洞从来没透明过（0.6.14 的"变白"）。
    #[test]
    fn b4_long_punch_hole_clears_exactly_the_given_rect() {
        unsafe {
            const W: usize = 64;
            const H: usize = 48;
            let (mut c, bmp) = mk_ctx(W as i32, H as i32, Palette::dark());
            let n = W * H * 4;
            /* 整块画布先铺一层**没有一个字节是 0** 的花纹：全 0 的缓冲分不出
               "清过"和"本来就 0"，那样三条反向断言都会变成恒真。 */
            for i in 0..n {
                *c.bits.add(i) = 0x40 | ((i % 0x2F) as u8);
            }
            let src: Vec<u8> = std::slice::from_raw_parts(c.bits, n).to_vec();

            let px = |c: &Ctx, x: usize, y: usize| -> [u8; 4] {
                let b = std::slice::from_raw_parts(c.bits, n);
                let o = (y * W + x) * 4;
                [b[o], b[o + 1], b[o + 2], b[o + 3]]
            };

            /* 洞 = x 10..15（不含 15）、y 12..16（不含 16） */
            c.punch_hole([10, 12, 5, 4]);

            /* ① 矩形内**逐像素**四字节全 0（不是只清四个角） */
            for y in 12..16usize {
                for x in 10..15usize {
                    assert_eq!(
                        px(&c, x, y),
                        [0, 0, 0, 0],
                        "矩形内 ({x},{y}) 必须四字节全 0 —— 预乘语义下这才是「完全透明」"
                    );
                }
            }
            /* ② 矩形外紧邻一圈：**一个字节都不许改** */
            for (x, y, why) in [
                (9usize, 12usize, "左边界外一列"),
                (15, 12, "右边界外一列"),
                (10, 11, "上边界外一行"),
                (10, 16, "下边界外一行"),
                (14, 16, "右下角外对角一格"),
            ] {
                let p = px(&c, x, y);
                let o = (y * W + x) * 4;
                assert_eq!(
                    p,
                    [src[o], src[o + 1], src[o + 2], src[o + 3]],
                    "{why} 被改动了：打洞只许清指定矩形"
                );
            }

            /* ③ 越界矩形：裁进画布，不许 panic、也不许碰矩形外的像素 */
            c.punch_hole([60, 44, 100, 100]);
            assert_eq!(px(&c, 63, 47), [0, 0, 0, 0], "贴到画布右下角的部分还是要清掉");
            assert_eq!(
                px(&c, 59, 47),
                {
                    let o = (47 * W + 59) * 4;
                    [src[o], src[o + 1], src[o + 2], src[o + 3]]
                },
                "越界矩形的左边界外一格不许被清"
            );
            assert_eq!(
                px(&c, 0, 0),
                [src[0], src[1], src[2], src[3]],
                "越界矩形的清理范围不许扩散到画布左上角"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ★ **`render()` 绝不许把洞填掉**（0.6.15 根因 3，本轮的核心保护）。
    ///
    /// 洞不是"清一次就完事"的动作，而是一个**状态**：只要它还开着，之后每一次重绘
    /// （鼠标动一下 → `on_move` → `render()`、提示条刷新、接帧成功那次 `render()`）
    /// 都必须把它重新打一遍。少了这一手，`fill_base` 会从 `base` / `dim` 整块重画，
    /// 洞立刻消失 —— 而 `long_grab_stable` 抓到的正是我们自己那张冻结帧，
    /// 于是"这一滚到底生效没有"永远判不出来（真机症状：页面一格都没滚，长图从没变长）。
    #[test]
    fn b4_long_render_never_refills_the_hole() {
        unsafe {
            const W: usize = 300;
            const H: usize = 200;
            let (mut c, bmp) = mk_ctx(W as i32, H as i32, Palette::dark());
            /* 真机上 `base` / `dim` 的 alpha 恒为 255（`mk_ctx` 造的是全 0），
               补上才和真机等价 —— 否则"洞外不透明"这条根本验不出来。 */
            for p in c.base.chunks_exact_mut(4) {
                p[3] = 255;
            }
            for p in c.dim.chunks_exact_mut(4) {
                p[3] = 255;
            }
            c.sel = Some([40, 30, 60, 40]);
            c.areas = vec![[40, 30, 60, 40]];
            c.long_rect = [40, 30, 60, 40];
            c.render();

            let px = |c: &Ctx, x: i32, y: i32| -> [u8; 4] {
                let b = std::slice::from_raw_parts(c.bits, W * H * 4);
                let o = ((y as usize) * W + x as usize) * 4;
                [b[o], b[o + 1], b[o + 2], b[o + 3]]
            };
            assert_eq!(px(&c, 45, 35)[3], 255, "前置：正常渲染之后这块是不透明的");

            c.long_hole_open();
            assert_eq!(px(&c, 45, 35), [0, 0, 0, 0], "前置：洞打开了");
            assert_eq!(
                c.long_hole,
                Some([40, 30, 60, 40]),
                "打洞时必须把**裁过之后**的矩形记进 `long_hole`（`render` 靠它补洞）"
            );

            /* ★★ 被保护的那一句：`render()` 之后洞必须还在 */
            c.render();
            assert_eq!(
                px(&c, 45, 35),
                [0, 0, 0, 0],
                "render() 把洞填掉了 —— 抓帧抓到的就是这张冻结帧，长截图永远判成「没滚」"
            );
            assert_eq!(px(&c, 40, 30), [0, 0, 0, 0], "洞的左上角也要还在");
            assert_eq!(px(&c, 99, 69), [0, 0, 0, 0], "洞的右下角也要还在");
            /* 洞外必须还是**不透明的实画面**：不是"重绘一次整块变透明" */
            for (x, y) in [
                (39i32, 35i32),
                (100, 35),
                (45, 29),
                (45, 70),
                (5, 5),
                (295, 195),
            ] {
                assert_eq!(px(&c, x, y)[3], 255, "洞外 ({x},{y}) 必须不透明");
            }
            /* 连着重绘几次也一样：不是"只在第一帧碰巧留着" */
            c.render();
            c.render();
            assert_eq!(px(&c, 70, 50), [0, 0, 0, 0], "连着重绘几次，洞也必须还在");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// `long_hole_close()` 是**唯一**的收尾动作：摘掉状态 + 把像素复原成不透明。
    ///
    /// 两步缺一不可：
    /// · 只 `render()` 不摘状态 → `render` 末尾又把洞打了一遍，画面永远停在洞上；
    /// · 只摘状态不 `render()` → `bits` 里还是四字节全 0，屏幕上是块透明窟窿
    ///   （而且交付会从这块 0 里裁图）。
    #[test]
    fn b4_long_hole_close_clears_state_and_restores_pixels() {
        unsafe {
            const W: usize = 300;
            const H: usize = 200;
            let (mut c, bmp) = mk_ctx(W as i32, H as i32, Palette::dark());
            for p in c.base.chunks_exact_mut(4) {
                p[3] = 255;
            }
            for p in c.dim.chunks_exact_mut(4) {
                p[3] = 255;
            }
            c.sel = Some([40, 30, 60, 40]);
            c.areas = vec![[40, 30, 60, 40]];
            c.long_rect = [40, 30, 60, 40];
            c.render();
            let before: Vec<u8> = std::slice::from_raw_parts(c.bits, W * H * 4).to_vec();

            c.long_hole_open();
            /* 模拟"洞开着的时候鼠标动了一下"（真机上一定会发生） */
            c.render();
            let px = |c: &Ctx, x: i32, y: i32| -> [u8; 4] {
                let b = std::slice::from_raw_parts(c.bits, W * H * 4);
                let o = ((y as usize) * W + x as usize) * 4;
                [b[o], b[o + 1], b[o + 2], b[o + 3]]
            };
            assert_eq!(px(&c, 45, 35), [0, 0, 0, 0], "前置：洞还在");

            c.long_hole_close();
            assert_eq!(
                c.long_hole, None,
                "收尾必须把洞的**状态**也摘掉，否则之后每次 render 都会再打一遍"
            );
            assert_eq!(px(&c, 45, 35)[3], 255, "收尾后洞里必须恢复不透明");
            let after: Vec<u8> = std::slice::from_raw_parts(c.bits, W * H * 4).to_vec();
            assert!(
                after == before,
                "收尾复原必须与打洞前逐字节相同（否则屏幕上留残影/洞）"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// **成功接帧之后洞继续开着**（0.6.15 口径：屏幕上是底下窗口的实时画面，
    /// 长图在背后增长）。
    ///
    /// 这条与上面两条是一组：`long_accept_frame` 里的 `render()` 只负责刷新提示条，
    /// 洞必须留下来 —— 否则用户滚一屏，框里"闪一下又变回静态图"，
    /// 也就是 owner 说的「滚动一下就闪一下」。
    #[test]
    fn b4_long_successful_roll_keeps_the_hole_open() {
        /* 宽度 4 的行块：每行内容由行号唯一决定（与既有长截图用例同一套造帧口径） */
        let rows = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (4 * h * 4) as usize];
            for y in 0..h {
                for x in 0..4 {
                    let o = ((y * 4 + x) * 4) as usize;
                    v[o] = ((from + y) * 7) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.enter_long();
            /* `enter_long` 之后补 alpha：等价于真机那张不透明的冻结图
               （这里只影响"洞外不透明"这条断言，不影响拼接本身）。 */
            for p in c.base.chunks_exact_mut(4) {
                p[3] = 255;
            }
            for p in c.dim.chunks_exact_mut(4) {
                p[3] = 255;
            }
            c.long_shot = Some(LongShot {
                px: rows(0, 10),
                w: 4,
                h: 10,
            });
            /* 取样矩形放在 (8, 6)：抓帧是"整屏抓一次再按 `long_rect` 裁"，
               所以注入的假帧自己也要放在 (8, 6)，裁剪偏移才会是 (0, 0)。 */
            c.long_rect = [8, 6, 4, 10];

            /* 注入一帧"往下滚了 4 行"的假帧（10 行 + 4 行 = 14 行） */
            LONG_TEST_SHOT.with(|s| {
                s.borrow_mut().push(screen::Shot {
                    x: 8,
                    y: 6,
                    w: 4,
                    h: 10,
                    rgba: rows(4, 10),
                });
            });
            assert!(c.wheel_at(200, 200, -1, false), "向下滚必须被长截图吃掉");
            assert_eq!(
                c.long_shot.as_ref().map(|l| l.h),
                Some(14),
                "前置：这一滚必须真的接上（否则下面的断言测的是失败路径）"
            );
            /* 0.6.16 改用"抓帧期间隐藏覆盖层"之后，成功路径也**不留洞**：
               洞那条路（打穿命中测试）已被真机证伪 —— 滚轮按焦点投递，而焦点被
               覆盖层拿走了。所以这里断言的语义反过来了：成功接帧后必须没有洞状态，
               画面靠 `render()` 画好再 `ShowWindow`。 */
            assert_eq!(
                c.long_hole, None,
                "0.6.16 起改用隐藏窗口抓帧，成功后不该残留洞状态"
            );
            /* 没有洞了，画布必须是**完整不透明**的（否则 show 出来会透出桌面）：
               取样矩形内的 alpha 一律 255，且这块应当是"新帧"（base 已被 accept 写回）。 */
            let px = |c: &Ctx, x: i32, y: i32| -> [u8; 4] {
                let stride = (c.w as usize) * (c.h as usize) * 4;
                let b = std::slice::from_raw_parts(c.bits, stride);
                let o = ((y as usize) * (c.w as usize) + x as usize) * 4;
                [b[o], b[o + 1], b[o + 2], b[o + 3]]
            };
            assert_eq!(px(&c, 8, 6)[3], 255, "取样矩形左上角必须不透明");
            assert_eq!(px(&c, 11, 15)[3], 255, "取样矩形右下角必须不透明");
            assert_eq!(px(&c, 50, 50)[3], 255, "矩形外也必须不透明");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// **手动滚动（0.6.17 "B 方案"）的静默契约**：`long_accept_frame_ex(quiet = true)`
    /// 在"拼不上"时一个字都不许弹。
    ///
    /// 为什么这条值得单独钉：手滚是连续的，一次滚动会产出好几个中间态帧，其中
    /// 一半必然判 `nooverlap`。若走会弹提示的那一支，提示条就是每秒闪九次
    /// "这一滚没拼上" —— 功能其实在正常工作，但没人会这么认为。
    /// 反向也要钉：注入路径（`long_accept_frame`）必须**照旧弹**，否则用户主动滚了
    /// 一格、画面没变、也没有一句话，只会判定"截图卡死了"。
    #[test]
    fn b4_long_live_accept_is_silent_the_wheel_path_is_not() {
        /* 与既有长截图用例同一套造帧口径：4 宽，每行内容由行号唯一决定 */
        let rows = |from: i32, h: i32| -> Vec<u8> {
            let mut v = vec![0u8; (4 * h * 4) as usize];
            for y in 0..h {
                for x in 0..4 {
                    let o = ((y * 4 + x) * 4) as usize;
                    v[o] = ((from + y) * 7) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.long_rect = [8, 6, 4, 10];
            c.long_shot = Some(LongShot {
                px: rows(0, 10),
                w: 4,
                h: 10,
            });
            c.notice = None;

            /* 行值集合与长图完全不交（81..103 对 0..63）→ 一定没有重叠 */
            let far = rows(999, 10);
            assert!(
                !c.long_accept_frame_ex(&far, 10, true),
                "前置：这一帧与长图没有重叠，必须判拼不上"
            );
            assert!(
                c.notice.is_none(),
                "手动滚动这一支拼不上时不许弹提示（每帧一句会把提示条刷成噪声）"
            );
            assert!(
                c.long_shot.is_some(),
                "拼不上也必须把用户攒下来的长图原样放回（失败路径吞数据是最重的错）"
            );

            assert!(
                !c.long_accept_frame(&far, 10),
                "前置：同一条判据，注入路径也拼不上"
            );
            assert!(
                c.notice.is_some(),
                "注入路径（用户主动滚一格）拼不上时必须说一句，静默等于界面卡死"
            );
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-i-1 **纯色帧守卫**（`frame_is_uniform`）四档：全同 / 差一个字节 / 只差 alpha /
    /// 尺寸非法。
    ///
    /// 这条纯函数是"这一块读不到内容"的唯一眼睛（见它的文档）。两个方向都要钉：
    /// - **放宽**（把只差一个字节的帧也当纯色）→ 真内容被误杀，长截图永远拼不上一屏；
    /// - **收紧**（忽略尺寸校验）→ 抓帧坏掉时返回一个越界读的 `true`，
    ///   把"坏帧"伪装成"纯色"，用户看到的提示就完全对不上病因。
    #[test]
    fn b4_long_uniform_frame_detector() {
        /* 4×3 全同（BGRA = 9,8,7,255） */
        let mut all = vec![0u8; (4 * 3 * 4) as usize];
        for p in all.chunks_exact_mut(4) {
            p.copy_from_slice(&[9, 8, 7, 255]);
        }
        assert!(frame_is_uniform(&all, 4, 3), "整片 RGB 相同 = 纯色");

        /* 只有一个像素的 G 通道差 1 → 不是纯色（真内容最容易被误杀的就是这一档） */
        let mut one_byte = all.clone();
        /* 第 6 个像素（下标 24..28，BGRA）的 G 通道：原来是 8，改成 9 = 差 1。
           ⚠️ 别写成 `= 8`：那和原值相同、等于没改，这条断言就必然红
           （第一版正是这么写的，红在"差一个字节就不是纯色"）。 */
        one_byte[25] = 9;
        assert!(
            !frame_is_uniform(&one_byte, 4, 3),
            "差一个字节就不是纯色（否则真内容会被误杀）"
        );

        /* alpha 不同但 RGB 相同 → **仍算纯色**：`crop_rgba` 的 alpha 恒 255，
           拿它参与判断只会让"纯色"这件事漏判。 */
        let mut alpha_only = all.clone();
        alpha_only[3] = 1;
        assert!(
            frame_is_uniform(&alpha_only, 4, 3),
            "只差 alpha 仍算纯色（alpha 不参与判断）"
        );

        /* 1×1 天然是纯色（边界情况：不是 `false`） */
        assert!(frame_is_uniform(&all[..4], 1, 1), "单像素帧 trivial 为纯色");

        /* 尺寸/长度非法 → 一律 `false`（那是"帧坏了"，不是"纯色"） */
        assert!(!frame_is_uniform(&all, 0, 3), "宽度非法不是纯色");
        assert!(!frame_is_uniform(&all, 4, 0), "高度非法不是纯色");
        assert!(!frame_is_uniform(&all, -4, 3), "负宽度不是纯色");
        assert!(!frame_is_uniform(&all, 4, 4), "缓冲不够长不是纯色（抓帧坏了）");
        assert!(!frame_is_uniform(&[], 1, 1), "空缓冲不是纯色");
    }

    /// ⑤-i-2 **纯色帧绝不许进拼接**：抓到一片纯色必须报 `Blank` 并给一句人话，
    /// 长图**一行都不许变**。
    ///
    /// 为什么这条要单独测：纯色帧与长图尾部"任何位置都对得上"，
    /// `stack_overlap` 会挑出一个完全自负的极小重叠解 —— 成品看着拼上了，内容全错。
    /// 所以它必须走**结局**，不是"拼一下试试"。
    #[test]
    fn b4_long_blank_frame_is_reported_not_stitched() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            /* **与真机等价**：`run` 里 `base` / `dim` 的 alpha 恒 255（`mk_ctx` 造的是全 0）。
               不补这一步，下面那条"洞填回来了没有"就判不出来 ——
               洞（alpha 0）和复原（alpha 也是 0）逐字节一样。 */
            for p in c.base.chunks_exact_mut(4) {
                p[3] = 255;
            }
            for p in c.dim.chunks_exact_mut(4) {
                p[3] = 255;
            }
            c.enter_long();
            let h0 = c.long_shot.as_ref().map(|l| l.h).unwrap_or(-1);
            assert!(h0 > 0, "前提：进入长截图时已经有一帧冻结内容");
            /* `enter_long` 自己会弹一句提示，先清掉，后面才好断言"这一滚说了什么" */
            c.notice = None;
            /* 取样矩形缩到 4×10（抓帧注入的就是这个尺寸），注入一张**纯色**帧：
               它和 `base`（`wheel_ctx` 里是全 0）不同 → 会被当成"新内容"，
               再被纯色守卫生拦下 → `Blank`。 */
            c.long_rect = [0, 0, 4, 10];
            let mut uni = vec![0u8; (4 * 10 * 4) as usize];
            for p in uni.chunks_exact_mut(4) {
                p.copy_from_slice(&[30, 40, 50, 255]);
            }
            LONG_TEST_SHOT.with(|s| {
                s.borrow_mut().push(screen::Shot {
                    x: 0,
                    y: 0,
                    w: 4,
                    h: 10,
                    rgba: uni,
                })
            });
            assert!(c.wheel_at(200, 200, -1, false), "滚轮仍归长截图消费");
            let msg = c.notice.clone().map(|(m, _)| m).unwrap_or_default();
            assert!(
                msg.contains("纯色"),
                "纯色帧必须明确报出来（实际提示：{msg}）"
            );
            assert_eq!(
                c.long_shot.as_ref().map(|l| l.h),
                Some(h0),
                "纯色帧不许把长图拼长（拼上去的内容全是错的、且不可恢复）"
            );
            assert!(c.long_on, "只验证结局：这一滚不许顺手把长截图关掉");
            /* **洞必须填回来**（QA 复判指出的缺口）：`Blank` 分支漏了
               `long_hole_close()` 的话，选区块会停在"四字节全 0"的洞上 ——
               屏幕上留一块透出桌面的洞，比闪烁严重得多，而这正是本模块
               反复强调的那条不变量。只用文案和行数断言是守不住的。 */
            let alpha_at = |c: &Ctx, x: i32, y: i32| -> u8 {
                let px = std::slice::from_raw_parts(c.bits, (c.w * c.h * 4) as usize);
                px[((y as usize) * (c.w as usize) + x as usize) * 4 + 3]
            };
            assert_eq!(
                alpha_at(&c, 1, 5),
                255,
                "Blank 结局也必须把洞填回来（否则屏幕上留一块透出桌面的洞）"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-i-3 **注入闩**：`long_injecting = true` 时 `WM_MOUSEWHEEL` 必须在最前面
    /// 就返回，一个像素都不许动、一句提示都不许弹。
    ///
    /// 为什么这条是**死锁防线**而不是"礼貌性检查"：`long_scroll_target` 注入的
    /// 那一记滚轮若被我们自己收下，`WM_MOUSEWHEEL` → `wheel_at` → `long_scroll`
    /// 会在 `CTX` 锁已被外层握着的状态下再锁一次 —— std 的 Mutex 不可重入，
    /// 整条 UI 线程当场冻住（用户只能杀进程）。
    ///
    /// 用 `wnd_proc` 本体（而不是只调 `wheel_at`）来测，是因为**闩判在 `wnd_proc` 里**：
    /// 只测 `wheel_at` 证明不了那一句 `return 0` 真的在最前面。
    /// `h = 0` 是安全的：闩开着时它连 `ScreenToClient` 都走不到。
    #[test]
    fn b4_long_injecting_latch_swallows_our_own_wheel() {
        unsafe {
            let lparam: isize = ((200isize & 0xFFFF) << 16) | (200isize & 0xFFFF);
            /* 一记"向下"的滚轮（delta = -120） */
            let wparam: usize = ((((-120i32) as u32) & 0xFFFF) << 16) as usize;

            /* ① 闩**开着**：滚轮必须被吃掉（线宽不动、不弹提示） */
            let (mut c, bmp) = wheel_ctx();
            let w0 = c.width;
            c.notice = None;
            c.long_injecting = true;
            *CTX.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            assert_eq!(
                wnd_proc(0, WM_MOUSEWHEEL, wparam, lparam),
                0,
                "闩开着时这一条消息必须原样吃掉（返回 0，不往下分派）"
            );
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            let c = g.take().expect("ctx 还在");
            assert_eq!(c.width, w0, "闩开着时线宽一个像素都不许动");
            assert!(c.notice.is_none(), "闩开着时不许弹任何提示");
            drop(g);
            DeleteDC(c.mem);
            DeleteObject(bmp);

            /* ② **对照**：同一个点、同一条消息，闩**关着**时必须真的走进 `wheel_at`
                  （否则上面那条可能只是"滚轮整体失效"，什么也证明不了） */
            let (mut c, bmp) = wheel_ctx();
            let w0 = c.width;
            c.notice = None;
            c.long_injecting = false;
            *CTX.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            assert_eq!(wnd_proc(0, WM_MOUSEWHEEL, wparam, lparam), 0);
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            let c = g.take().expect("ctx 还在");
            assert_ne!(c.width, w0, "对照：闩关着时滚轮必须改线宽");
            drop(g);
            DeleteDC(c.mem);
            DeleteObject(bmp);

            /* ③ **`dwExtraInfo` 标记**：真机上那一记回声要等整轮抓帧（最长 ~900ms）
                  才被派发，时间窗兜不住（见 `INJECT_TAG` 的注释）。这里用
                  `SetMessageExtraInfo` 伪造"当前这条消息带着我们的标记"，
                  验证 `wnd_proc` 认得出、吃掉、并且把诊断计数 +1。
                  ——这是唯一能把"回声判据"本身测到的方式（比只断言某个字段被赋值强）。 */
            let (mut c, bmp) = wheel_ctx();
            let w0 = c.width;
            c.notice = None;
            c.long_injecting = false; /* 闩关着，只靠标记也要吃掉 */
            *CTX.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            SetMessageExtraInfo(INJECT_TAG as isize);
            assert_eq!(
                wnd_proc(0, WM_MOUSEWHEEL, wparam, lparam),
                0,
                "带我们标记的滚轮（注入回声）必须被吃掉"
            );
            SetMessageExtraInfo(0);
            assert_eq!(
                GetMessageExtraInfo(),
                0,
                "测完必须把本线程的 extra info 复位，否则会影响后面的用例"
            );
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            let c = g.take().expect("ctx 还在");
            assert_eq!(c.width, w0, "回声不许改线宽");
            assert_eq!(c.long_echo_n, 1, "吃掉一条回声，诊断计数必须 +1");
            drop(g);
            DeleteDC(c.mem);
            DeleteObject(bmp);

            /* ④ **反例（这条比 ③ 更值钱）**：带**别人**签名的滚轮绝不许被吞。
                  触摸/笔提升成鼠标时 `dwExtraInfo` 是 `0xFF515700`（`MI_WP_SIGNATURE`），
                  不少鼠标驱动也有自己的值。若判据被写成"非零即回声"，这些**真实**滚轮
                  会被永久吞掉 —— 比自滚更难查（用户只觉得滚轮失灵）。
                  QA 探针：把 `== INJECT_TAG` 改成 `!= 0`，补这条之前 150 条全绿。 */
            let (mut c, bmp) = wheel_ctx();
            let w0 = c.width;
            c.notice = None;
            c.long_injecting = false;
            *CTX.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            SetMessageExtraInfo(0xFF51_5700u32 as isize);
            assert_eq!(wnd_proc(0, WM_MOUSEWHEEL, wparam, lparam), 0);
            SetMessageExtraInfo(0);
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            let c = g.take().expect("ctx 还在");
            assert_ne!(
                c.width, w0,
                "带触摸/笔签名的**真实**滚轮必须照常生效，不许被当成注入回声"
            );
            assert_eq!(c.long_echo_n, 0, "不是我们的回声，计数不许动");
            drop(g);
            DeleteDC(c.mem);
            DeleteObject(bmp);

            /* ④ **反例：别人家的签名绝不许被当成回声**（QA 复判指出的缺口）。
                  触摸 / 笔提升成鼠标时系统会带 `MI_WP_SIGNATURE = 0xFF515700`，
                  不少键鼠驱动也有自己的值。判据一旦写成"非零就算"，这些
                  **真滚轮**会被永久吞掉 —— 那比自滚更难查：页面永远不滚，
                  而日志里 `echo` 还一路在涨，看上去像"穿透一直失效"。
                  这条用例存在的唯一理由就是把"必须**精确**相等"钉死：
                  探针验过，把 `== INJECT_TAG` 改成 `!= 0` 之前没有任何用例会红。 */
            let (mut c, bmp) = wheel_ctx();
            let w0 = c.width;
            c.notice = None;
            c.long_injecting = false;
            *CTX.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            SetMessageExtraInfo(0xFF51_5700); /* 触摸/笔签名，别人的 */
            assert_eq!(wnd_proc(0, WM_MOUSEWHEEL, wparam, lparam), 0);
            SetMessageExtraInfo(0);
            assert_eq!(
                GetMessageExtraInfo(),
                0,
                "测完必须把本线程的 extra info 复位，否则会影响后面的用例"
            );
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            let c = g.take().expect("ctx 还在");
            assert_ne!(
                c.width, w0,
                "带别人签名的是**真滚轮**，必须照常生效（判成非零就吞 = 永久吞真滚轮）"
            );
            assert_eq!(c.long_echo_n, 0, "不是我们的回声，诊断计数一次都不许动");
            drop(g);
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-i-4 `SendInput` 的 `cbSize` 契约：x64 下 `INPUT` = 40 字节、`MOUSEINPUT` = 32。
    ///
    /// 为什么值得一条测：`SendInput` 靠 `cbSize` 算"每条事件多长"，给错了它可能
    /// 按错位解析（不是简单地失败）—— 那会注入出一个乱掉的鼠标事件，比"滚不动"难查得多。
    /// 结构体是手写 `#[repr(C)]` 的，尺寸**必须**有东西钉住。
    #[test]
    fn long_input_struct_has_the_win32_size() {
        /* 三个常量也钉住：手写的 win32 常量错一位**不会报错**，只会静默地
           "注入了一个别的标志 / 挂了一个别的样式"，比崩溃难查得多。 */
        assert_eq!(INPUT_MOUSE, 0, "INPUT.type 的鼠标取值");
        assert_eq!(MOUSEEVENTF_WHEEL, 0x0800, "MOUSEEVENTF_WHEEL");
        assert_eq!(WS_EX_TRANSPARENT, 0x20, "WS_EX_TRANSPARENT");
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(
                std::mem::size_of::<MouseInput>(),
                32,
                "MOUSEINPUT 在 x64 上是 32 字节（末尾那个 ULONG_PTR 是 8 字节）"
            );
            assert_eq!(
                std::mem::size_of::<Input>(),
                40,
                "INPUT 在 x64 上是 40 字节：type(4) + 4 字节填充 + mi(32)"
            );
        }
    }

    /// ⑤-j **"这一滚没生效"要认出来**：洞里露出的是界面实时画面，
    /// 若抓到的和屏幕上那帧逐字节相同，就说明页面根本没动 —— 不许当成新帧接上去。
    ///
    /// 注入口是队列，所以"滚两次都一样"这条路径喂得出来（`LONG_ROLL_TRIES` = 2）。
    #[test]
    fn b4_long_no_scroll_is_reported_not_stitched() {
        unsafe {
            let (mut c, bmp) = wheel_ctx();
            c.enter_long();
            let rows = |from: i32, h: i32| -> Vec<u8> {
                let mut v = vec![0u8; (4 * h * 4) as usize];
                for y in 0..h {
                    for x in 0..4 {
                        let o = ((y * 4 + x) * 4) as usize;
                        v[o] = ((from + y) * 7) as u8;
                        v[o + 3] = 255;
                    }
                }
                v
            };
            c.long_shot = Some(LongShot {
                px: rows(0, 10),
                w: 4,
                h: 10,
            });
            c.long_rect = [0, 0, 4, 10];
            /* `wheel_ctx` 的 `base` 是全 0；注入一张全 0 的帧 = "画面一个像素都没变"。
               推两张：一滚最多转发两次，两次都一样才算"真没滚动"。 */
            LONG_TEST_SHOT.with(|s| {
                for _ in 0..2 {
                    s.borrow_mut().push(screen::Shot {
                        x: 0,
                        y: 0,
                        w: 4,
                        h: 10,
                        rgba: vec![0u8; (4 * 10 * 4) as usize],
                    });
                }
            });
            assert!(c.wheel_at(200, 200, -1, false), "滚轮仍归长截图消费");
            let msg = c.notice.clone().map(|(m, _)| m).unwrap_or_default();
            assert!(
                msg.contains("没生效"),
                "画面没变必须报「这一滚没生效」（实际提示：{msg}）"
            );
            assert_eq!(
                c.long_shot.as_ref().map(|l| l.h),
                Some(10),
                "没滚动时长图不许变长（不许把旧内容再拼一遍）"
            );
            assert!(
                LONG_TEST_SHOT.with(|s| s.borrow().is_empty()),
                "两张假帧都该被取走"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑤-k 「停稳了没有」的判据：**整行在动**要报，**窄段动画**要豁免。
    ///
    /// 这条纯函数是"等平滑滚动停下来"的唯一眼睛，四个场景各钉一条：
    /// ① 整幅平移 → 9 条采样行全部算"变了"；
    /// ② 闪烁插入符（一条采样行里只有 2px 不同）→ **不算变**（正是删掉 `<=1`
    ///    那条放宽的前提：不靠"放过一条"，靠"看它变了多少"）；
    /// ③ 内部滚动面板（只有一条采样行变，但整行都变）→ **算变**（QA 的探针路径）；
    /// ④ 很窄的选区（W=6）：阈值下限 8px > 行宽 6px → 整行变也只算 6px，
    ///    **判不出来** —— 这是已声明的退化（真机宽 2560 不碰）。
    #[test]
    fn b4_long_row_diffs_tells_a_shift_from_a_blink() {
        const W: i32 = 400; // 够宽：thr = max(400/64, 8) = 8
        const H: i32 = 400;
        let frame = |from: i32| -> Vec<u8> {
            let mut v = vec![0u8; (W * H * 4) as usize];
            for y in 0..H {
                for x in 0..W {
                    let o = ((y * W + x) * 4) as usize;
                    v[o] = ((from + y) * 7) as u8;
                    v[o + 3] = 255;
                }
            }
            v
        };
        let a = frame(0);
        /* ① 同一张 → 0 条 */
        assert_eq!(long_row_diffs(&a, &a, W, H), 0, "同一张必须判 0 条");
        /* ① 整幅平移 1 行 → 9 条采样行全变 */
        assert_eq!(
            long_row_diffs(&a, &frame(1), W, H),
            9,
            "整幅平移必须让所有采样行都算变"
        );
        /* 采样点是 i*(H-1)/8，H=400 时中间那条是 199（不是 200） */
        let mid = ((4 * (H - 1)) / 8) as usize;
        /* ② 闪烁插入符：只有中间那条采样行变，且只差 2 个像素 → 不算变 */
        let mut blink = a.clone();
        let row = mid * (W as usize) * 4;
        blink[row] = blink[row].wrapping_add(99);
        blink[row + 4] = blink[row + 4].wrapping_add(99);
        assert_eq!(
            long_row_diffs(&a, &blink, W, H),
            0,
            "2px 的差异是插入符/噪点，必须豁免，否则这类页面永远等不到停稳"
        );
        /* ③ 内部滚动面板：同样只有中间那条采样行变，但整行都变了 → 算变 */
        let mut panel = a.clone();
        let row = mid * (W as usize) * 4;
        for x in 0..W as usize {
            panel[row + x * 4] = panel[row + x * 4].wrapping_add(99);
        }
        assert_eq!(
            long_row_diffs(&a, &panel, W, H),
            1,
            "内部面板整行滚动必须算变（QA 的 H5 探针就是这条堵住的）"
        );
        /* ④ 很窄的选区：阈值 8 > 行宽 6 → 整行变也判不出来（已声明的退化） */
        const NW: i32 = 6;
        let narrow_a = vec![0u8; (NW * 8 * 4) as usize];
        let mut narrow_b = narrow_a.clone();
        for x in 0..NW as usize {
            narrow_b[x * 4] = 9;
        }
        assert_eq!(
            long_row_diffs(&narrow_a, &narrow_b, NW, 8),
            0,
            "W=6 时整行变只有 6px < 阈值 8 —— 这是已声明的退化，不是回归"
        );
        /* ⑤ 尺寸不合法 → 给 i32::MAX（调用方据此判"用不了"，绝不能落成"停稳"） */
        assert_eq!(long_row_diffs(&a, &a, 0, H), i32::MAX);
        assert_eq!(long_row_diffs(&[], &a, W, H), i32::MAX);
    }

    /* ================= ⑥ Tab 切拼接方向 ================= */

    /// ⑥ 方向状态机：默认纵向、toggle 是闭环、HUD 文案跟着变。
    #[test]
    fn b4_stack_dir_toggles_and_labels() {
        assert_eq!(StackDir::Vertical.label(), "纵向拼一张");
        assert_eq!(StackDir::Horizontal.label(), "横向拼一张");
        assert_eq!(StackDir::Vertical.toggle(), StackDir::Horizontal);
        assert_eq!(StackDir::Vertical.toggle().toggle(), StackDir::Vertical);

        unsafe {
            let (mut c, bmp) = mk_ctx(300, 200, Palette::dark());
            assert_eq!(c.stack_dir, StackDir::Vertical, "默认必须是纵向（0.6.11 的唯一行为）");
            c.stack_dir = c.stack_dir.toggle();
            assert_eq!(c.stack_dir, StackDir::Horizontal);
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// ⑥-b 交付尺寸：两块 / 三块，横纵两个方向都等于各块之和（team 的硬要求）。
    ///
    /// 直接走 `stack_blocks`（`crop_png_stack_dir` 只是它 + PNG 编码），
    /// 与 `deliver_from` 用的是**同一个**函数。
    #[test]
    fn b4_delivery_size_is_sum_of_blocks() {
        /* 画布要**装得下所有块**：`stack_blocks` 会先把块夹进画布，
           出界的块会被裁小（或直接丢掉）—— 那时"和"就对不上了。 */
        let (w, h) = (1024, 1024);
        let src = vec![0u8; (w * h * 4) as usize];
        /* 两块：300×200 + 120×80 */
        let two = [[0, 0, 300, 200], [0, 400, 120, 80]];
        let (_, ww, hh) = stack_blocks(&src, w, h, &two, StackDir::Vertical).unwrap();
        assert_eq!((ww, hh), (300, 280), "纵：宽取最宽块，高 = 200+80");
        let (_, ww, hh) = stack_blocks(&src, w, h, &two, StackDir::Horizontal).unwrap();
        assert_eq!((ww, hh), (420, 200), "横：宽 = 300+120，高取最高块");

        /* 三块 */
        let three = [[0, 0, 100, 50], [0, 100, 60, 70], [0, 200, 40, 30]];
        let (_, _, hh) = stack_blocks(&src, w, h, &three, StackDir::Vertical).unwrap();
        assert_eq!(hh, 150, "纵：50+70+30");
        let (_, ww, _) = stack_blocks(&src, w, h, &three, StackDir::Horizontal).unwrap();
        assert_eq!(ww, 200, "横：100+60+40");
    }

    /* ================= ④ 整条边都能拖 ================= */

    /// ④ 四类点位：边中点 / 边 1/4 处 / 角 / 块中心。
    ///
    /// 前三个必须给**对应的把手**，块中心必须是 `None`（= 拖整块）。
    #[test]
    fn b4_edge_drag_works_along_the_whole_border() {
        unsafe {
            let (mut c, bmp) = mk_ctx(600, 400, Palette::dark());
            let sel = [100, 80, 200, 120];
            c.sel = Some(sel);
            c.tool = Tool::Select;
            let (x, y, w, h) = (sel[0], sel[1], sel[2], sel[3]);
            let (mx, my) = (x + w / 2, y + h / 2);
            let (qx, qy) = (x + w / 4, y + h / 4);

            /* 边中点 */
            assert_eq!(c.handle_hit(mx, y), Some(4), "上边中点");
            assert_eq!(c.handle_hit(mx, y + h), Some(5), "下边中点");
            assert_eq!(c.handle_hit(x, my), Some(6), "左边中点");
            assert_eq!(c.handle_hit(x + w, my), Some(7), "右边中点");
            /* 边 1/4 处（owner 的核心诉求：不在中点也能拖） */
            assert_eq!(c.handle_hit(qx, y), Some(4), "上边 1/4 处");
            assert_eq!(c.handle_hit(qx, y + h), Some(5), "下边 1/4 处");
            assert_eq!(c.handle_hit(x, qy), Some(6), "左边 1/4 处");
            assert_eq!(c.handle_hit(x + w, qy), Some(7), "右边 1/4 处");
            /* 角（对角缩放，优先级高于边） */
            assert_eq!(c.handle_hit(x, y), Some(0), "左上角");
            assert_eq!(c.handle_hit(x + w, y + h), Some(3), "右下角");
            /* 块中心 = 拖块 */
            assert_eq!(c.handle_hit(mx, my), None, "块中心必须还是「拖块」");
            assert_eq!(c.handle_hit(x + w / 2, y + h / 2 + 1), None, "中心附近同样拖块");

            /* 指针也要跟着（整条边上都得给出对应方向，不是只在角上） */
            assert_eq!(c.cursor_kind_at(qx, y), CursorKind::SizeNS, "上边 1/4 处该是 ↕");
            assert_eq!(c.cursor_kind_at(x, qy), CursorKind::SizeWE, "左边 1/4 处该是 ↔");
            assert_eq!(c.cursor_kind_at(x, y), CursorKind::SizeNWSE, "左上角该是对角");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= ⑦ 尖头不再钝（owner 2026-12-02） ================= */

    /// 箭头长度与线身退让的**纯函数**口径。
    #[test]
    fn b4_arrow_len_and_backoff_rules() {
        /* 长线：随线宽等比（8 + 3×线宽）——头不再比线身肥出一大截 */
        assert_eq!(arrow_len(6, 1000.0), 26.0);
        assert_eq!(arrow_len(24, 1000.0), 80.0);
        assert_eq!(arrow_len(1, 40.0), 11.0);
        /* 短线：夹到线长 60%，下限 6px —— 三角不许把整条线吃掉 */
        assert_eq!(arrow_len(6, 20.0), 12.0);
        assert_eq!(arrow_len(6, 0.0), 6.0);
        /* 退让：无 = 0；三角 = 0.7×hl（方头藏进三角里）；圆 / 平头 = w/2（方头停在端点上） */
        assert_eq!(shaft_backoff(EndStyle::None, 6, 1000.0), 0.0);
        assert!((shaft_backoff(EndStyle::Arrow, 6, 1000.0) - 26.0 * 0.7).abs() < 1e-4);
        assert_eq!(shaft_backoff(EndStyle::Round, 6, 1000.0), 3.0);
        assert_eq!(shaft_backoff(EndStyle::Square, 6, 1000.0), 3.0);
        /* 退让必须小于装饰长度（不许留缝）：0.7×hl + w/2 < hl 对一切线宽成立 */
        for wv in 1..=24 {
            let hl = arrow_len(wv, 10_000.0);
            assert!(
                shaft_backoff(EndStyle::Arrow, wv, 10_000.0) + wv as f32 / 2.0 < hl,
                "w={wv}: 方头会戳出三角尖，退让量不够"
            );
        }
    }

    /// 尖端必须只剩三角：距尖 2px 的竖直截面上墨高 ≤ 4px（老画法这里是整条 w=6 的方头）。
    #[test]
    fn b4_arrow_tip_is_sharp_not_blunted() {
        unsafe {
            let (mut c, bmp) = mk_ctx(480, 160, Palette::dark());
            let ink = 0x1122_33u32;
            c.draw_op(&Op::Arrow(
                (60, 80),
                (420, 80),
                ink,
                6,
                EndStyle::None,
                EndStyle::Arrow,
            ));
            let px = std::slice::from_raw_parts(c.bits, (480 * 160 * 4) as usize);
            let ink_rows = |x: i32| -> i32 {
                let mut n = 0;
                for y in 0..160 {
                    let o = ((y as usize) * 480 + x as usize) * 4;
                    let v = ((px[o + 2] as u32) << 16) | ((px[o + 1] as u32) << 8) | px[o] as u32;
                    if v == ink {
                        n += 1;
                    }
                }
                n
            };
            /* 尖端附近必须有墨（三角没消失），且只有三角的细宽度 —— 钝头 = 整条 6px */
            assert!(ink_rows(416) >= 1, "距尖 4px 处必须有墨");
            let near = ink_rows(418);
            assert!(
                (1..=4).contains(&near),
                "距尖 2px 处墨高 {near}，钝头（老画法）是 6"
            );
            /* 线身宽度不许变：距尖 30px（超出三角 29px）正好是纯线身 = 6px */
            assert_eq!(ink_rows(390), 6, "线身宽度被改动了");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 样本图：头×尾 4×4 + 短线 / 最粗线 / 双端箭头，输出 PNG 给 owner 肉眼判。
    ///
    /// 行 = 头档、列 = 尾档，顺序都是 `EndStyle::ALL`（箭头 → 无 → 圆头 → 平头）；
    /// 每条都是**水平、从左往右** 180px。跑法：`cargo test ... b4_arrow_gallery_png`，
    /// 产物 `.workbuddy/arrow-gallery.png`。
    #[test]
    fn b4_arrow_gallery_png() {
        unsafe {
            let (mut c, bmp) = mk_ctx(980, 560, Palette::dark());
            let ink = 0xE5484Du32; // 与标注默认红同族，深底上清楚
            let styles = EndStyle::ALL;
            for (r, hs) in styles.iter().enumerate() {
                for (col, ts) in styles.iter().enumerate() {
                    let x0 = 40 + col as i32 * 230;
                    let y = 40 + r as i32 * 80;
                    c.draw_op(&Op::Arrow((x0, y), (x0 + 180, y), ink, 6, *hs, *ts));
                }
            }
            /* 短线（默认档）：20 / 40 / 80 —— 三角不许吃掉整条线 */
            for (i, len) in [20i32, 40, 80].iter().enumerate() {
                let x0 = 40 + i as i32 * 110;
                c.draw_op(&Op::Arrow(
                    (x0, 372),
                    (x0 + len, 372),
                    ink,
                    6,
                    EndStyle::None,
                    EndStyle::Arrow,
                ));
            }
            /* 最粗（w=24，默认档）：三角不许被方头顶平 */
            c.draw_op(&Op::Arrow(
                (400, 380),
                (700, 380),
                ink,
                24,
                EndStyle::None,
                EndStyle::Arrow,
            ));
            /* 双端都是箭头：两端不许互相抢、线身不许穿透 */
            c.draw_op(&Op::Arrow(
                (40, 470),
                (340, 470),
                ink,
                6,
                EndStyle::Arrow,
                EndStyle::Arrow,
            ));
            /* 圆头 / 平头放大看：粗线 12px，端点该是"包圆 / 截平"而不是鼓包 / 丁字 */
            c.draw_op(&Op::Arrow(
                (400, 460),
                (700, 460),
                ink,
                12,
                EndStyle::None,
                EndStyle::Round,
            ));
            c.draw_op(&Op::Arrow(
                (400, 510),
                (700, 510),
                ink,
                12,
                EndStyle::None,
                EndStyle::Square,
            ));

            let (w, h) = (c.w, c.h);
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            let px = std::slice::from_raw_parts(c.bits, (w * h * 4) as usize);
            for o in (0..px.len()).step_by(4) {
                rgba.extend_from_slice(&[px[o + 2], px[o + 1], px[o], 255]);
            }
            let png = screen::png_of_raw(&rgba, w as u32, h as u32).expect("样本图 PNG 编码失败");
            let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../.workbuddy");
            let _ = std::fs::create_dir_all(dir);
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../.workbuddy/arrow-gallery.png");
            std::fs::write(path, png).expect("样本图写盘失败");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= ⑧ 圆头随线宽变（owner：「还是没有根据粗细进行变化」） ================= */

    /// ⑧-a 圆头半径的**分档口径**：w=1 也看得出是圆，六档直径严格递增且有上界。
    ///
    /// owner 看过样本图后选的是「**圆帽略鼓**」（直径约线宽 1.4~1.6 倍），
    /// 所以系数从 0.95 收成 0.65。判据按**直径**（`pdisc` 从 -r 铺到 +r，直径 = 2r+1），
    /// 因为肉眼看见的是直径。
    #[test]
    fn b8_arrow_round_head_scales_with_width() {
        let tip = (200, 100);
        let right = (60.0f32, 0.0f32);
        let disc_r = |w: i32| -> i32 {
            match end_shape(tip, right, w, EndStyle::Round) {
                Some(EndShape::Disc(cx, cy, r)) => {
                    assert_eq!((cx, cy), tip, "圆头圆心必须在端点上（w={w}）");
                    r
                }
                other => panic!("圆头该给圆盘，实际 {other:?}"),
            }
        };

        /* 六档实测直径：这一组数就是给 owner 对账用的，改公式必须同步改它 */
        let table = [
            (1i32, 5i32),
            (3, 7),
            (6, 11),
            (12, 19),
            (18, 27),
            (24, 35),
        ];
        for (w, want_d) in table {
            let d = disc_r(w) * 2 + 1;
            assert_eq!(d, want_d, "w={w} 的圆头直径应为 {want_d}px，实际 {d}px");
        }

        /* ① 细线也得是个"圆"而不是"圆角"（5px 是 1px 线的下限） */
        assert!(disc_r(1) * 2 + 1 >= 5, "w=1 的圆头直径不能小于 5px");

        /* ② 单调递增；**除 1→3 那一档**之外相邻差 ≥ 4px（差太小肉眼分不出来）。
           ⚠️ 1→3 只差 2px（5→7）是**有意为之**：w=1 的 5px 已经是"看得见的下限"，
           公式在细线这一段被下限压平了 —— 把它也要求 ≥4 只会逼着把 1px 线画成 9px 的球。 */
        for i in 1..table.len() {
            let (wa, da) = (table[i - 1].0, table[i - 1].1);
            let (wb, db) = (table[i].0, table[i].1);
            assert!(db > da, "w={wa}→{wb}：直径必须变大（{da} → {db}）");
            if wa >= 3 {
                assert!(
                    db - da >= 4,
                    "w={wa}→{wb}：直径只差 {}px，肉眼分不出粗细变化",
                    db - da
                );
            }
        }

        /* ③ **上界**（以前没有，导致"调肥"测不出来）：w ≥ 6 时直径/线宽 ≤ 2.0。
              实测 11/6=1.83、19/12=1.58、27/18=1.50、35/24=1.46，有余量但不许再涨。 */
        for (w, d) in table {
            if w >= 6 {
                assert!(
                    (d as f32) <= 2.0 * (w as f32),
                    "w={w} 的圆头直径 {d}px 超过线宽 2 倍（{:.2}×）—— 又调肥了",
                    d as f32 / w as f32
                );
            }
        }

        /* ④ 圆盘必须盖住线身方头：半径 > w/2，且退让量 < 半径 */
        for w in 1..=24 {
            let r = disc_r(w);
            assert!(
                r as f32 > w as f32 / 2.0,
                "w={w}: 圆盘半径 {r} 盖不住 w/2 的方头"
            );
            assert!(
                shaft_backoff(EndStyle::Round, w, 10_000.0) < r as f32,
                "w={w}: 线身退让量必须小于圆盘半径"
            );
        }

        /* ⑤ 与平头一眼可分：平头给的是横杠（垂直于线身），圆头是圆盘 */
        assert!(
            matches!(
                end_shape(tip, right, 12, EndStyle::Square),
                Some(EndShape::Bar(..))
            ),
            "平头必须是横杠，不许退化成和圆头一样的东西"
        );
    }

    /// ⑧-b 样本图：w = 1/3/6/12/18/24 六条水平线的**圆头端**，最后一条同位置画平头做对照。
    ///
    /// 深色底 + 红笔，与截图里的标注态一致（这样 owner 一眼就能判"够不够明显"）。
    /// 跑法：`cargo test ... b8_arrow_round_gallery_png`，
    /// 产物 `.workbuddy/arrow-round-gallery.png`。
    #[test]
    fn b8_arrow_round_gallery_png() {
        unsafe {
            let (mut c, bmp) = mk_ctx(760, 580, Palette::dark());
            let ink = 0xE5484Du32; // 与标注默认红同族，深底上清楚
            /* 从上到下：w 依次 1 / 3 / 6 / 12 / 18 / 24，全部只画**尾端**圆头 */
            for (i, w) in [1i32, 3, 6, 12, 18, 24].iter().enumerate() {
                let y = 60 + i as i32 * 72;
                c.draw_op(&Op::Arrow(
                    (60, y),
                    (620, y),
                    ink,
                    *w,
                    EndStyle::None,
                    EndStyle::Round,
                ));
            }
            /* 平头对照：同样的 w=24、同样的位置关系，只换端点样式 */
            c.draw_op(&Op::Arrow(
                (60, 520),
                (620, 520),
                ink,
                24,
                EndStyle::None,
                EndStyle::Square,
            ));

            let (w, h) = (c.w, c.h);
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            let px = std::slice::from_raw_parts(c.bits, (w * h * 4) as usize);
            for o in (0..px.len()).step_by(4) {
                rgba.extend_from_slice(&[px[o + 2], px[o + 1], px[o], 255]);
            }
            let png = screen::png_of_raw(&rgba, w as u32, h as u32).expect("样本图 PNG 编码失败");
            let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../.workbuddy");
            let _ = std::fs::create_dir_all(dir);
            let path =
                concat!(env!("CARGO_MANIFEST_DIR"), "/../.workbuddy/arrow-round-gallery.png");
            std::fs::write(path, png).expect("样本图写盘失败");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

}

#[cfg(test)]
mod color_panel_tests {
    /*! 内嵌色板 + 取色器（AM-C1）的单测。

        这一批覆盖三件事，每一件都是"错了也不会崩、只是用户觉得别扭"的那类缺陷：
        ① HSV ↔ RGB 换算（面板上每一像素都靠它，偏一档色相就整块错）；
        ② 面板版式（贴下 / 翻上 / 夹屏 —— 翻错方向面板就跑到屏幕外，点不到）；
        ③ 落点 → 取值的映射与 Esc 层级（面板开着按 Esc 绝不能取消整次截图）。

        跑法：`cargo test --release --manifest-path src-tauri/Cargo.toml color_panel` */

    use super::bar_preview::mk_ctx;
    use super::*;

    /// 一棵"面板能贴住"的上下文：有选区 + 铅笔工具。
    ///
    /// 为什么必须挑铅笔这类**带颜色的工具**：只有它们的二级条尾巴上才有那颗
    /// 「当前色」色块（`kinds_of` 的 `color_tail`），面板才有锚点。
    /// 二级条**手工摆位**（不走 `subbar_layout`）：版式用例要能任意指定锚点，
    /// 而 `subbar_layout` 自己会把条夹进屏内，夹完之后就测不出"面板出屏"了。
    ///
    /// 铅笔那条的尺寸：笔尖 40 + 分隔 5 + 4 + 当前色 30 + 4 + 色板 158 = 241，
    /// 当前色色块左边界 = 二级条左边界 + 49（40 + 5 + 4）。
    unsafe fn panel_ctx(
        w: i32,
        h: i32,
        pal: Palette,
        bar_at: (i32, i32),
        open: bool,
    ) -> (Box<Ctx>, isize) {
        let (mut c, bmp) = mk_ctx(w, h, pal);
        c.sel = Some([20, 20, 200, 160]);
        c.areas = vec![[20, 20, 200, 160]];
        c.tool = Tool::Pen;
        c.subbar = [bar_at.0, bar_at.1, 241, SUB_H];
        if open {
            c.open_color_panel();
        }
        (c, bmp)
    }

    /* ================= ① HSV ↔ RGB ================= */

    /// 往返一致（每通道误差 ≤ 1）。
    ///
    /// 钉的是"面板上看到的色 = 存下去再读回来的色"：差 1 以内是取整误差（用户看不出），
    /// 差 2 就说明公式里有一项写错了（例如把 `m` 当成了 `v`）。
    #[test]
    fn color_panel_hsv_round_trip() {
        let samples = [
            0x000000u32, 0xFFFFFF, 0xFF0000, 0x00FF00, 0x0000FF, 0xF5222D, 0x7F7F7F, 0x123456,
            0xABCDEF, 0x010203, 0xFEDCBA, 0x808080,
        ];
        for c in samples {
            let (h, s, v) = rgb_to_hsv(c);
            let back = hsv_to_rgb(h, s, v);
            for (shift, name) in [(16u32, "R"), (8, "G"), (0, "B")] {
                let a = (c >> shift) & 0xFF;
                let b = (back >> shift) & 0xFF;
                assert!(
                    a.abs_diff(b) <= 1,
                    "0x{c:06X} 的 {name} 通道往返偏了 {}（h={h:.3} s={s:.3} v={v:.3}）",
                    a.abs_diff(b)
                );
            }
        }
    }

    /// 边界：0 与 360 同色、六个主色相、S=0 灰、V=0 黑。
    ///
    /// "两端连续"是色带能首尾相接的前提 —— 这里给 360 而不是 359，验的是**色相是环**
    /// 这件事；面板填色用的是 0..359，两条口径不冲突（359 与 0 的差肉眼不可见）。
    #[test]
    fn color_panel_hsv_boundaries() {
        assert_eq!(hsv_to_rgb(0.0, 1.0, 1.0), 0xFF0000, "h=0 是纯红");
        assert_eq!(hsv_to_rgb(360.0, 1.0, 1.0), 0xFF0000, "h=360 必须和 h=0 同色");
        assert_eq!(hsv_to_rgb(120.0, 1.0, 1.0), 0x00FF00, "h=120 是纯绿");
        assert_eq!(hsv_to_rgb(240.0, 1.0, 1.0), 0x0000FF, "h=240 是纯蓝");

        /* S=0 → 灰度，与色相无关（这也是"色相在灰上反算不回来"的根源） */
        for h in [0.0f32, 37.0, 200.0, 359.9] {
            assert_eq!(
                hsv_to_rgb(h, 0.0, 0.5),
                0x808080,
                "S=0 必须是灰度，与色相无关（h={h}）"
            );
        }
        /* V=0 → 黑，与色相/饱和度都无关 */
        for (h, s) in [(0.0f32, 1.0f32), (120.0, 0.5), (300.0, 0.0)] {
            assert_eq!(
                hsv_to_rgb(h, s, 0.0),
                0x000000,
                "V=0 必须是黑（h={h} s={s}）"
            );
        }
        /* 越界输入要落回同一个环上（拖拽时可能出现 -0.0001 这种浮点毛刺，
           而 `hp as i32` 一旦拿到负数就会掉进非法扇区） */
        assert_eq!(
            hsv_to_rgb(-30.0, 1.0, 1.0),
            hsv_to_rgb(330.0, 1.0, 1.0),
            "负色相必须折回 330"
        );
        assert_eq!(
            hsv_to_rgb(390.0, 1.0, 1.0),
            hsv_to_rgb(30.0, 1.0, 1.0),
            "超过 360 的色相必须折回 30"
        );
    }

    /* ================= ② 版式 ================= */

    /// 贴下：锚点色块正下方 4px，左边界与色块对齐。
    #[test]
    fn color_panel_layout_sticks_below_the_swatch() {
        unsafe {
            /* 二级条 (100, 300) → 当前色色块 [149, 300, 30, 40] → 面板贴到 y = 344 */
            let (c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), true);
            assert_eq!(
                c.color_panel,
                [149, 344, CP_W, CP_H],
                "面板该贴在色块正下方 4px、左边界对齐"
            );
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 翻上：下方放不下就翻到色块上方（与 `drop_layout` 同一套翻转逻辑）。
    #[test]
    fn color_panel_layout_flips_above_when_no_room_below() {
        unsafe {
            /* 画布高 500：344 + 204 + 4 = 552 > 500 → 翻上去，底边离色块 4px */
            let (c, bmp) = panel_ctx(1400, 500, Palette::dark(), (100, 300), true);
            assert_eq!(
                c.color_panel,
                [149, 300 - 4 - CP_H, CP_W, CP_H],
                "下方放不下必须翻到色块上方（否则面板一大半在屏幕外，点不到）"
            );
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 左右夹屏内：贴到屏幕右/左边缘时整体平移，不许出屏。
    #[test]
    fn color_panel_layout_clamps_into_the_screen() {
        unsafe {
            /* 右：二级条摆到 1340 → 色块 [1385, …] → 面板右边界要夹到 w - 4 */
            let (c, bmp) = panel_ctx(1400, 900, Palette::dark(), (1340, 300), true);
            assert_eq!(c.color_panel[0], 1400 - CP_W - 4, "右边界夹进屏内");
            assert_eq!(c.color_panel[0] + c.color_panel[2], 1400 - 4);
            DeleteDC(c.mem);
            DeleteObject(bmp);

            /* 左：二级条摆到 -60 → 色块 [-15, …] → 面板左边界夹到 4 */
            let (c, bmp) = panel_ctx(1400, 900, Palette::dark(), (-60, 300), true);
            assert_eq!(c.color_panel[0], 4, "左边界夹进屏内");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 版式自洽：所有块都在面板内（`CP_H` 算错一格，最下面的预设格就会被裁掉）。
    #[test]
    fn color_panel_geometry_fits_inside_the_panel() {
        let g = ColorGeom::rel();
        for (name, r) in [
            ("SV 方块", g.sv),
            ("色相条", g.hue),
            ("当前色", g.swatch),
            ("hex 文本", g.hex),
            ("预设格", g.palette),
        ] {
            assert!(
                r[0] >= 0 && r[1] >= 0 && r[0] + r[2] <= CP_W && r[1] + r[3] <= CP_H,
                "{name} {r:?} 超出面板 {CP_W}×{CP_H}"
            );
        }
        /* 预设格必须正好塞满：多 1px 就会被卡片底裁掉一条边 */
        assert_eq!(g.palette[1] + g.palette[3], CP_H - CP_PAD, "最后一行必须贴着下内距");
    }

    /* ================= ③ 落点 → 取值 ================= */

    /// SV 方块与色相条的坐标定义 + 夹取。
    ///
    /// **坐标定义（本用例就是它的规范）**：横轴 s = 0→1（左→右）、纵轴 v = 1→0（上→下）。
    /// 四角分别是 左上 = 白、右上 = 纯色相、左下 / 右下 = 黑；中心 = (0.5, 0.5)。
    #[test]
    fn color_panel_sv_and_hue_mapping() {
        let r = [100, 200, 176, 104];
        let (x0, y0) = (r[0], r[1]);
        let (xl, yb) = (r[0] + r[2] - 1, r[1] + r[3] - 1);

        assert_eq!(sv_at(r, x0, y0), (0.0, 1.0), "左上 = 白（无饱和、满明度）");
        assert_eq!(sv_at(r, xl, y0), (1.0, 1.0), "右上 = 纯色相（满饱和、满明度）");
        assert_eq!(sv_at(r, x0, yb), (0.0, 0.0), "左下 = 黑");
        assert_eq!(sv_at(r, xl, yb), (1.0, 0.0), "右下 = 黑");

        let (s, v) = sv_at(r, x0 + (r[2] - 1) / 2, y0 + (r[3] - 1) / 2);
        assert!(
            (s - 0.5).abs() < 0.01 && (v - 0.5).abs() < 0.01,
            "中心该是 (0.5, 0.5)，实际 ({s:.3}, {v:.3})"
        );

        /* 拖出方块：夹取到端点（取色器手感 —— 拖到边上停住，而不是"断了"） */
        assert_eq!(sv_at(r, -500, 5000), (0.0, 0.0), "方块左下方夹到 (0,0)");
        assert_eq!(sv_at(r, 9999, -9999), (1.0, 1.0), "方块右上方夹到 (1,1)");

        let hb = [100, 400, 176, 12];
        assert_eq!(hue_at(hb, hb[0]), 0.0, "左端 = 色相 0");
        assert!(
            (hue_at(hb, hb[0] + hb[2] - 1) - 359.0).abs() < 0.01,
            "右端 = 色相 359（色带就按 t*359 填的，两端才连续）"
        );
        let mid = hue_at(hb, hb[0] + (hb[2] - 1) / 2);
        assert!((mid - 179.5).abs() < 2.0, "中点≈179.5，实际 {mid:.2}");
        assert_eq!(hue_at(hb, -999), 0.0, "条外左侧夹到 0");
        assert!((hue_at(hb, 99999) - 359.0).abs() < 0.01, "条外右侧夹到 359");
    }

    /* ================= ④ 状态机 ================= */

    /// **面板开着按 Esc 只关面板、不结束会话**。
    ///
    /// 这一条是 P0 级：写错的话用户只是想收面板，结果丢掉整张截图和已经画好的标注。
    #[test]
    fn color_panel_esc_only_closes_the_panel() {
        unsafe {
            let (mut c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), true);
            assert!(c.color_open, "前提：面板开着");
            assert!(c.color_panel[2] > 0, "前提：面板有几何");
            assert!(c.done.is_none(), "前提：会话还没结束");

            assert!(c.esc_closes_color_panel(), "第一档必须吃掉这一记 Esc");
            assert!(!c.color_open, "Esc 只收面板");
            assert_eq!(
                c.color_panel, [0; 4],
                "收面板要连几何一起清 —— 留着旧矩形会让鼠标在虚空里被吃掉"
            );
            assert!(
                c.done.is_none(),
                "**不许顺手取消整次截图**：用户丢的是整张图 + 已画的标注"
            );

            /* 第二记 Esc 才轮到后面的档位（面板已经关了，第一档不再命中） */
            assert!(!c.esc_closes_color_panel(), "面板已关，这一档不该再响应");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// **回弹**：明度拖到底（黑）再拖回来，色相必须还在原处。
    ///
    /// 真源是 `color_hsv`（拖拽中保留精确 hue），不是每帧从 `self.color` 反算 ——
    /// 反算在黑色上给不出色相，只能回 0 = 红，用户看到的就是"我的绿色自己变成红了"。
    #[test]
    fn color_panel_drag_does_not_rebound() {
        unsafe {
            let (mut c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), true);
            let g = c.color_geom();

            /* ① 色相拖到 120（绿） */
            let hx = g.hue[0] + (120.0 / 359.0 * (g.hue[2] - 1) as f32).round() as i32;
            c.color_apply_at(ColorPart::Hue, hx, g.hue[1] + 4);
            let (h1, s1, _) = c.hsv_now();
            assert!((h1 - 120.0).abs() < 3.0, "色相应接近 120，实际 {h1:.2}");
            /* 拖色相**不许**动 s/v（否则拖一下色相就跳回满饱和满明度） */
            assert!(s1 > 0.5, "拖色相时 s 该保持原值，实际 {s1:.3}");

            /* ② 明度拖到底 = 黑 */
            c.color_apply_at(ColorPart::Sv, g.sv[0] + 100, g.sv[1] + g.sv[3] - 1);
            assert_eq!(c.color, 0x000000, "明度拖到底必须是黑");
            let (h2, _, v2) = c.hsv_now();
            assert!(v2 <= 0.001, "v 该是 0，实际 {v2:.4}");
            assert!(
                (h2 - h1).abs() < 0.001,
                "黑色时色相必须原样保留（回弹就是在这里丢的）：{h1:.2} → {h2:.2}"
            );

            /* ③ 拖回中间：还是那个绿 —— 用户真正看到的"回弹"就是这一步 */
            c.color_apply_at(ColorPart::Sv, g.sv[0] + 100, g.sv[1] + g.sv[3] / 2);
            let (h3, _, v3) = c.hsv_now();
            assert!((h3 - h1).abs() < 0.001, "拖回来色相还得是原来那个：{h1:.2} → {h3:.2}");
            assert!(v3 > 0.4 && v3 < 0.6, "拖到中间明度该≈0.5，实际 {v3:.3}");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 夹取之后继续拖，颜色与手柄**都必须一动不动**。
    ///
    /// 这条钉的是 `on_move` 里那个"没变就不重绘"的判据：判据要是写松了（例如只比
    /// 鼠标坐标），拖到端点继续拖就会每帧白画一整屏 2560×1600，快速拖动直接掉帧。
    #[test]
    fn color_panel_drag_idles_after_clamping() {
        unsafe {
            let (mut c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), true);
            let g = c.color_geom();

            /* 拖到方块右下角外一大截：夹取到 (s,v) = (1,0) = 黑 */
            c.color_apply_at(ColorPart::Sv, g.sv[0] + 5000, g.sv[1] + 5000);
            let (c0, hsv0) = (c.color, c.hsv_now());
            assert_eq!(c0, 0x000000, "右下角外该夹到黑");

            /* 继续往外拖 5 次：颜色与 HSV 一个 bit 都不许动 */
            for k in 1..=5 {
                let (px, py) = (g.sv[0] + 5000 + k * 37, g.sv[1] + 5000 + k * 37);
                c.color_apply_at(ColorPart::Sv, px, py);
                assert_eq!(c.color, c0, "夹取之后颜色不许再变（否则每帧白重绘）");
                assert_eq!(c.hsv_now(), hsv0, "夹取之后 HSV 也不许变（否则取色环会飘）");
            }
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 点预设格：颜色就是那一格，并且**收起面板**（用户已经拿到确定的值）。
    #[test]
    fn color_panel_preset_hit_maps_to_palette_cell() {
        unsafe {
            let (c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), true);
            let pr = c.color_geom().palette;
            let step = PAL_CELL + PAL_GAP;
            /* 逐格验：每格左上角命中 → 就是 PALETTE[i]；格缝命中 → None */
            for (i, want) in PALETTE.iter().enumerate() {
                let (col, row) = ((i as i32) % PAL_COLS, (i as i32) / PAL_COLS);
                let px = pr[0] + col * step;
                let py = pr[1] + row * step;
                assert_eq!(
                    c.color_preset_at(px, py),
                    Some(*want),
                    "第 {i} 格左上角该命中 0x{want:06X}"
                );
                assert_eq!(
                    c.color_preset_at(px + PAL_CELL, py),
                    None,
                    "第 {i} 格右侧的 2px 缝不该命中任何颜色"
                );
            }
            /* 预设格区域之外 → None */
            assert_eq!(c.color_preset_at(pr[0], pr[1] - 1), None);
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= ⑥ 消息路径（QA 复判新增的三条） =================
       这几条**故意走真正的 `on_mouse` / `wheel_at`**，而不是只测那几个纯函数 ——
       QA 指出的两个 hold（"看不见的面板白吃 Esc"、"命中顺序只能靠读代码保证"）
       都发生在**调用顺序**上，单测单个函数永远抓不住。 */

    /// 面板"半开"时**不许白吃一记 Esc**（QA 复判 hold ①）。
    ///
    /// 可达路径（QA 给的真机状态）：面板开着 → 拖角把手把选区缩到 7~8px
    /// （`Drag::Resize` 只要求 `> 6`，而 `has_sel` 要求 `> 8`）→ 主条与面板一起消失，
    /// 但 `color_open` 还是 true。这时只看 `color_open` 的话，用户眼前空无一物、
    /// 按 Esc 第一下什么都不发生，第二下才退会话 —— 手感上就是"Esc 坏了一次"。
    #[test]
    fn color_panel_esc_never_eats_a_key_while_invisible() {
        unsafe {
            let (mut c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), true);
            assert!(c.color_panel[2] > 0, "前提：一开始面板是看得见的");

            /* 把选区缩成 8×8：`has_sel()` 要求 > 8，于是为假 —— 这就是那个中间态 */
            c.sel = Some([20, 20, 8, 8]);
            c.color_panel_layout();
            assert!(c.color_open, "前提：几何清了、`color_open` 还在（故意保留，拉回来要能重现）");
            assert_eq!(c.color_panel, [0; 4], "前提：几何已经为零");

            assert!(
                !c.esc_closes_color_panel(),
                "看不见的面板不许吃这一记 Esc（否则第一下按键像没反应）"
            );
            assert!(!c.color_open, "顺手把状态清干净，别留一个关不掉的幽灵");
            assert!(c.done.is_none(), "这一档不置 done —— 退出会话由后面那档决定");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 面板压住二级条那颗色块时，**面板先拿命中**（QA 复判指出的根因）。
    ///
    /// 摆法：把面板手工摆成与色块格**完全重叠**（现实里"翻到色块上方"时面板会压住
    /// 主条，是同一类重叠）。手工摆而不走布局，是为了不依赖 `bar_layout` 的算式 ——
    /// 这里要钉的是 `on_mouse` 里 ⓪ 段与二级条那段的**先后**，不是几何。
    ///
    /// 同一个点分两次走：面板关着 → 命中色块（开面板）；面板开着压在上面 → 命中面板
    /// （拖色，且**不许换工具**）。前半段证明"这个点确实是色块格"，后半段才说得通。
    #[test]
    fn color_panel_hit_beats_the_subbar() {
        unsafe {
            /* ① 面板关着：同一个点必须落在「当前色」色块上 */
            let (mut c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), false);
            let swatch = c.sub_rect(SubKind::Swatch).expect("铅笔二级条有色块");
            let p = (swatch[0] + 28, swatch[1] + 20);
            assert!(inside(swatch, p.0, p.1), "前提：落点在色块格里");
            *CTX.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            on_mouse(true, p.0, p.1);
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            let mut c = g.take().expect("ctx 还在");
            assert!(c.color_open, "前提：面板关着时这个点是「点色块 = 开面板」");
            c.color_drag = None;
            DeleteDC(c.mem);
            DeleteObject(bmp);
            drop(g);

            /* ② 面板开着、且手工摆成压在那个色块上：必须命中面板，不许穿透 */
            let (mut c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), false);
            let swatch = c.sub_rect(SubKind::Swatch).expect("铅笔二级条有色块");
            c.color_open = true;
            c.color_hsv = Some(rgb_to_hsv(c.color));
            c.color_panel = swatch;
            let g0 = c.color_geom();
            /* SV 方块从 panel+(8,8) 起，取一个又落在 SV 方块里、又落在色块格里的点 */
            let p = (g0.sv[0] + 10, g0.sv[1] + 20);
            assert!(inside(g0.sv, p.0, p.1), "前提：落点在 SV 方块里");
            assert!(inside(swatch, p.0, p.1), "前提：落点同时压在色块格上");

            /* `bar` 留空（`mk_ctx` 的默认 [0;4]）：否则 `on_mouse` 会先因为"按在条上"
               重绘一帧，把手工摆的面板位置冲掉，这条就白测了。 */
            assert!(!c.has_sel() || !inside(c.bar, p.0, p.1), "前提：落点不落在主条上");
            *CTX.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            on_mouse(true, p.0, p.1);
            let mut g = CTX.lock().unwrap_or_else(|e| e.into_inner());
            let mut c = g.take().expect("ctx 还在");
            assert_eq!(
                c.color_drag,
                Some(ColorPart::Sv),
                "面板必须**先**拿到命中；这里红了 = ⓪ 段被挪到二级条那段之后了"
            );
            assert!(c.color_open, "点面板不该把面板关掉");
            assert_eq!(c.tool, Tool::Pen, "点面板不许顺手换工具（穿透的典型症状）");
            c.color_drag = None;
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 面板压住滚轮：`wheel_at` 不许顺手改线宽。
    #[test]
    fn color_panel_blocks_the_wheel() {
        unsafe {
            let (mut c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), true);
            let p = (c.color_panel[0] + 100, c.color_panel[1] + 40);
            assert!(c.over_ui(p.0, p.1), "前提：面板算 UI（放大镜/指针都会让位）");
            let w0 = c.width;
            assert!(
                !c.wheel_at(p.0, p.1, 1, false),
                "压在取色面板上滚轮不许改线宽"
            );
            assert_eq!(c.width, w0, "线宽一个像素都不许动");
            /* 对照：画布上滚轮照样改线宽（证明上面那条不是因为"滚轮整体失效"） */
            assert!(c.wheel_at(700, 700, 1, false), "画布上滚轮必须改线宽");
            assert_ne!(c.width, w0);
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /// 切工具就收面板 —— 鼠标与键盘两条入口行为必须一致（QA 复判 hold ②）。
    #[test]
    fn color_panel_closes_when_the_tool_changes() {
        unsafe {
            let (mut c, bmp) = panel_ctx(1400, 900, Palette::dark(), (100, 300), true);
            assert!(c.color_open, "前提：面板开着");
            assert!(c.color_panel[2] > 0);
            /* 键盘那条路：字母键 → `pick_tool` → `set_tool`，完全不经过 `on_mouse` */
            c.pick_tool(Tool::Rect);
            assert!(
                !c.color_open,
                "键盘切工具也要收面板；否则和鼠标切工具是两种行为"
            );
            assert_eq!(c.color_panel, [0; 4], "几何要跟着清");

            /* 再开一次，验"再点一次已选中的工具 = 回 Select"那条分支也收
               （它不走 `set_tool`，自己补了一次） */
            c.open_color_panel();
            assert!(c.color_open);
            c.tool = Tool::Rect;
            c.bar_tool_click(Tool::Rect);
            assert_eq!(c.tool, Tool::Select, "前提：再点一次回 Select");
            assert!(!c.color_open, "回 Select 那条分支同样要收面板");
            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ================= ⑤ 离屏预览（给 owner 判观感） =================

       深色 / 浅色两套主题各出一张 PNG。底图是一条中性灰渐变 —— 模拟"面板压在截图内容上"：
       纯黑底判不出浅色卡片会不会糊，纯白底又看不出深色卡片的边界。

       跑法：`cargo test --release --manifest-path src-tauri/Cargo.toml color_panel_gallery_png`
       产物：`.workbuddy/color-panel-dark.png` / `.workbuddy/color-panel-light.png` */
    #[test]
    fn color_panel_gallery_png() {
        for (name, pal) in [("dark", Palette::dark()), ("light", Palette::light())] {
            unsafe {
                /* 480×480 + 二级条在 (130, 180) → 面板贴到 (175, 224)，四边都留在画面里 */
                let (mut c, bmp) = panel_ctx(480, 480, pal, (130, 180), true);
                assert!(
                    c.color_panel[2] > 0,
                    "{name}: 面板几何没算出来（预览会是一张空图）"
                );
                for y in 0..c.h {
                    for x in 0..c.w {
                        let t = (x + y) as f32 / (c.w + c.h) as f32;
                        let g = (48.0 + 120.0 * t) as u8;
                        c.put(x, y, g, g, g.saturating_add(16), 1.0);
                    }
                }
                c.draw_color_panel();

                let (w, h) = (c.w, c.h);
                let mut rgba = Vec::with_capacity((w * h * 4) as usize);
                let px = std::slice::from_raw_parts(c.bits, (w * h * 4) as usize);
                for o in (0..px.len()).step_by(4) {
                    rgba.extend_from_slice(&[px[o + 2], px[o + 1], px[o], 255]);
                }
                let png = screen::png_of_raw(&rgba, w as u32, h as u32)
                    .expect("色板预览 PNG 编码失败");
                let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../.workbuddy");
                let _ = std::fs::create_dir_all(dir);
                let path = format!(
                    "{}/../.workbuddy/color-panel-{name}.png",
                    env!("CARGO_MANIFEST_DIR")
                );
                std::fs::write(&path, png).expect("色板预览写盘失败");
                DeleteDC(c.mem);
                DeleteObject(bmp);
            }
        }
    }
}

#[cfg(test)]
mod sel_handles_tests {
    /*! 选区框八个把手（owner 参考图）的**绘制**单测 + 离屏预览。

        为什么单独一个模块：这批只关心 `draw_sel` 画了什么，和"色板面板""长截图"
        两条链一点关系都没有；塞进那两个模块只会让它们的"charter"变糊。

        为什么必须出 PNG 而不能只断言像素颜色：这次是**观感**改动（八个方块
        会不会挤成一坨、白圈在深色内容上够不够、内圈紫色在浅色内容上够不够）。
        像素断言只能证明"这儿有一个像素是紫的"，证明不了"一眼能数出八个"。
        所以：像素断言钉住**有没有**，PNG 交给 owner 判**好不好看**。

        范围：**只测绘制**。`handle_hit` 的命中判据（八个方向 / 整条边 / 小选区
        不被吃光）早就有用例钉着，本轮一个字没动，不在这里重复。

        跑法：`cargo test --release --manifest-path src-tauri/Cargo.toml sel_handles`
        产物：`.workbuddy/sel-handles-dark.png` / `.workbuddy/sel-handles-light.png` */

    use super::bar_preview::mk_ctx;
    use super::*;

    /// 取一格像素的 BGRA 四字节（`bits` 的字节序是 B,G,R,A —— 见 `Ctx::put`）。
    fn px(c: &Ctx, x: i32, y: i32) -> [u8; 4] {
        let b = unsafe { std::slice::from_raw_parts(c.bits, (c.w * c.h * 4) as usize) };
        let o = ((y as usize) * (c.w as usize) + x as usize) * 4;
        [b[o], b[o + 1], b[o + 2], b[o + 3]]
    }

    /// 把手内圈色在 `bits` 里的前三个字节（B,G,R）——`SEL_PURPLE` 是 0xRRGGBB。
    ///
    /// **刻意不看 `Palette`**：0.6.15 起选区框是固定紫，两套主题同一个值。
    /// 若这里改回 `pal.accent`，浅色主题下会把"蓝框"当成合格，等于放弃 owner 的要求。
    fn accent_bgr(_pal: Palette) -> [u8; 3] {
        [
            (SEL_PURPLE & 0xFF) as u8,
            ((SEL_PURPLE >> 8) & 0xFF) as u8,
            ((SEL_PURPLE >> 16) & 0xFF) as u8,
        ]
    }

    /// 断言"这个位置有一个把手"：中心是主题色 + 中心上方 4px 是白圈。
    ///
    /// 两个都要判，理由见 `draw_sel` 里那段 ⚠️：只判中心紫的话，
    /// "白圈被画到里面去了"（紫包白）这种改法照样能过 —— 而那正好是 owner
    /// 参考图的反面，且在浅色内容上会看不见。
    fn assert_handle(c: &Ctx, cx: i32, cy: i32, pal: Palette, what: &str) {
        let a = accent_bgr(pal);
        let mid = px(c, cx, cy);
        assert_eq!(
            [mid[0], mid[1], mid[2]],
            a,
            "{what}: 把手中心必须是主题色实心"
        );
        let ring = px(c, cx, cy - 4);
        assert_eq!(
            [ring[0], ring[1], ring[2]],
            [0xFF, 0xFF, 0xFF],
            "{what}: 中心上方 4px 必须是白圈（外圈白、内圈紫，不是反过来）"
        );
    }

    /// **八个把手都要画出来**（420×320 假截图 + 260×170 选区），并导出深/浅两版预览。
    ///
    /// 底图刻意**不用纯白**：白圈压在纯白上等于隐形，那样这张"预览图"就失去了
    /// 它唯一的用途（判白圈够不够）。所以用中性灰渐变 + 一块**深色**（压住上边）
    /// + 一块**浅色**（压住下边）+ 一块彩块：上下两条边的把手正好分别落在
    /// 最深和最浅的内容上，一眼就能看出白圈在两种极端背景上都成立。
    #[test]
    fn sel_handles_preview_png() {
        /* 选区：居中偏上，给 HUD 留出上方空间（HUD 压在把手上就数不清了） */
        const SEL: [i32; 4] = [60, 100, 260, 170];
        let (x, y, w, h) = (SEL[0], SEL[1], SEL[2], SEL[3]);

        for (name, pal) in [("dark", Palette::dark()), ("light", Palette::light())] {
            unsafe {
                let (mut c, bmp) = mk_ctx(420, 320, pal);
                c.sel = Some(SEL);
                c.areas = vec![SEL];
                c.tool = Tool::Select;
                /* 主条摆到选区**下方**：`draw_sel` 用 `bar` 判断 HUD 该不该翻到框内。
                   留 `[0;4]` 的话 HUD 会落到 (x, y+6)，正好压住左上角把手。 */
                c.bar = [110, 285, 200, BAR_H];

                /* ① 中性灰渐变底（112..178）：纯黑判不出浅色把手，纯白判不出白圈 */
                for yy in 0..c.h {
                    for xx in 0..c.w {
                        let t = (xx + yy) as f32 / (c.w + c.h) as f32;
                        let g = (112.0 + 66.0 * t) as u8;
                        c.put(xx, yy, g, g, g.saturating_add(4), 1.0);
                    }
                }
                /* ② 深色块压住**上边**（y 76..110 含 100）：白圈在深色内容上的样子 */
                c.pfill(40, 76, 340, 110, 0x1C1E26);
                /* ③ 浅色块压住**下边**（y 245..285 含 270）：白圈在浅色内容上的样子 */
                c.pfill(40, 245, 340, 285, 0xE8E6E0);
                /* ④ 一块彩块（选区内部，纯为让预览看起来像真的截图内容） */
                c.pfill(150, 140, 230, 210, 0x2E7D6B);

                c.draw_sel();

                /* ---- 像素断言：八个把手逐个点名（顺序与 `draw_sel` 一致） ---- */
                let (mx, my) = (x + w / 2, y + h / 2);
                assert_handle(&c, x, y, pal, &format!("{name} 左上角"));
                assert_handle(&c, x + w, y, pal, &format!("{name} 右上角"));
                assert_handle(&c, x, y + h, pal, &format!("{name} 左下角"));
                assert_handle(&c, x + w, y + h, pal, &format!("{name} 右下角"));
                assert_handle(&c, mx, y, pal, &format!("{name} 上边中点"));
                assert_handle(&c, mx, y + h, pal, &format!("{name} 下边中点"));
                assert_handle(&c, x, my, pal, &format!("{name} 左边中点"));
                assert_handle(&c, x + w, my, pal, &format!("{name} 右边中点"));

                /* ---- 导出 PNG（给 owner 判观感） ---- */
                let (cw, ch) = (c.w, c.h);
                let mut rgba = Vec::with_capacity((cw * ch * 4) as usize);
                let bits = std::slice::from_raw_parts(c.bits, (cw * ch * 4) as usize);
                for o in (0..bits.len()).step_by(4) {
                    rgba.extend_from_slice(&[bits[o + 2], bits[o + 1], bits[o], 255]);
                }
                let png = screen::png_of_raw(&rgba, cw as u32, ch as u32)
                    .expect("选区把手预览 PNG 编码失败");
                let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../.workbuddy");
                let _ = std::fs::create_dir_all(dir);
                let path = format!(
                    "{}/../.workbuddy/sel-handles-{name}.png",
                    env!("CARGO_MANIFEST_DIR")
                );
                std::fs::write(&path, png).expect("选区把手预览写盘失败");
                DeleteDC(c.mem);
                DeleteObject(bmp);
            }
        }
    }

    /// **窄条只画四角**：边中点把手在画不下的时候必须让位，否则八个 9×9 方块
    /// 会在短边方向连成一条紫带 —— 那时"八个把手"反而退化成"一圈花边"，
    /// 比 0.6.x 只画四个角更难认。
    ///
    /// 用 10×40 这条：宽 10 < 24 → 上下中点**不画**；高 40 ≥ 24 → 左右中点**照画**。
    /// 两半都断言，才证明门槛是"按方向各判各的"，而不是"整体一刀切"。
    ///
    /// `handle_hit` 在这种情况下仍然认八个方向（它按 `sw/4` 收缩热区），
    /// 所以这是**故意的**"能拖但不画"：窄条的边中点离角太近，
    /// 用户本来就分不清拖的是角还是边，画出来只会误导。
    #[test]
    fn sel_handles_skip_edge_mid_on_narrow_strip() {
        unsafe {
            let pal = Palette::dark();
            let (mut c, bmp) = mk_ctx(200, 300, pal);
            /* 选区放在 y=120：让 HUD 有地方翻到框**上方**（留 [0;4] 会压住把手） */
            let sel = [40, 120, 10, 40];
            c.sel = Some(sel);
            c.areas = vec![sel];
            c.tool = Tool::Select;
            c.bar = [0, 330, 100, BAR_H];
            /* 背景铺成中性灰：白圈与灰底必须能区分，断言才有意义 */
            c.pfill(0, 0, c.w, c.h, 0x808080);

            c.draw_sel();

            /* 四角照画 */
            assert_handle(&c, 40, 120, pal, "左上角");
            assert_handle(&c, 50, 120, pal, "右上角");
            assert_handle(&c, 40, 160, pal, "左下角");
            assert_handle(&c, 50, 160, pal, "右下角");
            /* 高 40 ≥ 24 → 左右中点照画 */
            assert_handle(&c, 40, 140, pal, "左边中点（h≥24 该画）");
            assert_handle(&c, 50, 140, pal, "右边中点（h≥24 该画）");
            /* 宽 10 < 24 → 上下中点**不画**。挑 (45, y-4)：这个点只落在"上边中点
               把手自己的白圈"里（左右两个角把手各占 x36..44 / x46..54，正好把它夹开），
               所以它是"画了没有"的干净判据 —— 画了就是白，没画就是灰底。 */
            let probe = px(&c, 45, 120 - 4);
            assert_ne!(
                [probe[0], probe[1], probe[2]],
                [0xFF, 0xFF, 0xFF],
                "宽 10 的窄条不许画上下中点把手（会和角连成一条紫带）"
            );
            assert_eq!(
                [probe[0], probe[1], probe[2]],
                [0x80, 0x80, 0x80],
                "这个探测点应该还是原来的灰底"
            );

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }
}

/* ======================================================================
   AM-0008：荧光笔（半透明）—— 一组"能红能绿"的钉子

   owner 的原话：「将记号笔改为荧光笔，功能有半透的效果，和现实中的一样。」
   （本文件里已经不出现旧名，所以这里也不写它 —— 见
   `the_old_name_is_gone_from_the_whole_file`，那条用例扫的是整个源文件。）

   实现口径：**半透明在绘制那一刻混掉，不写进 `bits` 的 alpha**（理由见 `MARKER_ALPHA`）。
   下面钉的就是那条公式，以及三个最容易写漏的边界：
   · 涂两遍更深（真荧光笔的叠色，**不许**做同色去重）；
   · 一笔之内同一像素只混一次（不然 0.40 的薄色被叠成实心 + 深浅斑块）；
   · 橡皮擦能把荧光笔逐字节擦回底图。
   ====================================================================== */
#[cfg(test)]
mod marker_hl_tests {
    use super::bar_preview::mk_ctx;
    use super::*;

    /// 造一块"像真截图"的画布：底图 / 压暗层都铺成**不透明**像素，且**左浅右深**。
    ///
    /// 为什么要自己铺：`mk_ctx` 的 `base` / `dim` 是全零（alpha = 0），而真机的冻结图
    /// alpha 恒 255 —— 橡皮擦用例要**逐字节**比 `base`，底图 alpha 不对就永远比不平。
    /// 左浅右深是为了让"混到哪个像素"一眼能看出来（也顺便覆盖深浅两种底）。
    unsafe fn hl_ctx(w: i32, h: i32) -> (Box<Ctx>, isize) {
        let (mut c, bmp) = mk_ctx(w, h, Palette::dark());
        for y in 0..h {
            for x in 0..w {
                let o = ((y as usize) * (w as usize) + x as usize) * 4;
                /* 左半浅灰（模拟白纸上的内容）、右半深灰（模拟暗色界面） */
                let v: u8 = if x < w / 2 { 0xC8 } else { 0x20 };
                for buf in [&mut c.base, &mut c.dim] {
                    buf[o] = v;
                    buf[o + 1] = v;
                    buf[o + 2] = v;
                    buf[o + 3] = 255;
                }
            }
        }
        c.fill_base();
        (c, bmp)
    }

    /// `bits` 里一个像素的 BGRA 四字节（字节序见 `Ctx::put`）
    fn px(c: &Ctx, x: i32, y: i32) -> [u8; 4] {
        let b = unsafe { std::slice::from_raw_parts(c.bits, (c.w * c.h * 4) as usize) };
        let o = ((y as usize) * (c.w as usize) + x as usize) * 4;
        [b[o], b[o + 1], b[o + 2], b[o + 3]]
    }

    /// `base` 里一个像素的四字节
    fn base_px(c: &Ctx, x: i32, y: i32) -> [u8; 4] {
        let o = ((y as usize) * (c.w as usize) + x as usize) * 4;
        [c.base[o], c.base[o + 1], c.base[o + 2], c.base[o + 3]]
    }

    /* ---------------- ① 混色公式（纯函数） ---------------- */

    /// `blend_over` 的三条端点行为 + alpha 恒 255。
    ///
    /// 全部用**具体数值**断言（不拿实现自己算一遍当期望值 —— 那样公式错了也会绿）。
    /// 取 `dst = (0x10, 0x80, 0xF0)` / `ink = #FFE94A`：
    /// · a = 0    → dst 原样；
    /// · a = 1    → 就是 ink；
    /// · a = 0.5  → 逐通道中点（0x10+0x4A)/2 = 45、(0x80+0xE9)/2 = 180.5 → 181、(0xF0+0xFF)/2 = 247.5 → 248；
    #[test]
    fn blend_over_endpoints_and_midpoint() {
        let dst = [0x10u8, 0x80, 0xF0, 255];
        /* #FFE94A 在 `bits` 里的字节序（B, G, R） */
        let ink = [0x4Au8, 0xE9, 0xFF, 255];

        assert_eq!(blend_over(dst, ink, 0.0), dst, "a=0 必须原样返回");
        assert_eq!(blend_over(dst, ink, 1.0), ink, "a=1 必须就是墨色本身");
        assert_eq!(
            blend_over(dst, ink, 0.5),
            [45u8, 181, 248, 255],
            "a=0.5 必须是两个通道值的中点（四舍五入）"
        );

        /* alpha 恒 255：连"底图本来半透明"也不许把它带出来 */
        assert_eq!(
            blend_over([1, 2, 3, 7], ink, 0.0)[3],
            255,
            "混完的像素必须不透明 —— 导出（crop_png / long_png）直接读这份 bits"
        );
        assert_eq!(
            blend_over([1, 2, 3, 7], ink, 0.4)[3],
            255,
            "同上（真混一次）"
        );

        /* 越界 alpha 按 0/1 夹住，别让 NaN / 负数漏进通道 */
        assert_eq!(blend_over(dst, ink, -1.0), dst, "a<0 夹成 0");
        assert_eq!(blend_over(dst, ink, 9.0), ink, "a>1 夹成 1");
    }

    /* ---------------- ② 涂两遍更深 ---------------- */

    /// 同一像素涂两遍必须**严格更深**（具体数值），而且第二遍是在**第一遍的结果**上混。
    ///
    /// 底 = 0xC8 灰，墨 = #FFE94A（B=0x4A, G=0xE9, R=0xFF），a = 0.40：
    /// · 一遍 → B = 200×0.6 + 74×0.4  = 149.6 → 150 (0x96)
    ///          G = 200×0.6 + 233×0.4 = 213.2 → 213 (0xD5)
    ///          R = 200×0.6 + 255×0.4 = 222.0 → 222 (0xDE)
    /// · 两遍 → B = 150×0.6 + 29.6    = 119.6 → 120 (0x78)
    ///          G = 213×0.6 + 93.2    = 221.0 → 221 (0xDD)
    ///          R = 222×0.6 + 102.0   = 235.2 → 235 (0xEB)
    #[test]
    fn two_coats_of_highlighter_are_strictly_deeper() {
        unsafe {
            let (mut c, bmp) = hl_ctx(240, 120);
            let line = vec![(20, 40), (100, 40)];
            /* 采样点在**左半（浅灰 0xC8）**：(60, 40)，笔宽 9 覆盖 y36..44 */
            assert_eq!(base_px(&c, 60, 40), [0xC8, 0xC8, 0xC8, 255], "前置：底图");

            c.draw_op(&Op::Marker(line.clone(), MARKER_INK, 9));
            let once = px(&c, 60, 40);
            assert_eq!(
                once,
                [0x96, 0xD5, 0xDE, 255],
                "涂一遍 = 底图与墨色按 MARKER_ALPHA 混一次（具体数值）"
            );

            c.draw_op(&Op::Marker(line, MARKER_INK, 9));
            let twice = px(&c, 60, 40);
            assert_eq!(
                twice,
                [0x78, 0xDD, 0xEB, 255],
                "涂两遍 = 在第一遍的结果上再混一次（具体数值）"
            );

            /* 严格更深：三个通道离底图都更远（不是"不相等"就算数）。
               期望差是上面那两个具体值算出来的：50/80、13/21、22/35。 */
            for (k, d1, d2) in [(0usize, 50, 80), (1, 13, 21), (2, 22, 35)] {
                assert_eq!(
                    (once[k] as i32 - 0xC8).abs(),
                    d1,
                    "通道 {k} 涂一遍与底图的差不对"
                );
                assert_eq!(
                    (twice[k] as i32 - 0xC8).abs(),
                    d2,
                    "通道 {k} 涂两遍与底图的差不对（必须比 {d1} 更深）"
                );
                assert!(d2 > d1, "通道 {k}：涂两遍必须比涂一遍更深");
            }
            assert_eq!(twice[3], 255, "叠两遍也不许变半透明");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ---------------- ③ 一笔之内不重复混 ---------------- */

    /// 一笔之内重叠处的像素必须**等于只混一次**的值。
    ///
    /// 这是最容易被实现漏掉、也最难在画面上复现的一条：粗线是"沿 Bresenham 每步
    /// 盖一个 lw×lw 方章"画的 ——
    /// · 一条**直线**上，某个像素会被相邻的 lw 个方章各盖一次（lw = 9 → 9 次）；
    /// · 折返的一笔，重叠处还要再多盖一遍。
    /// 不按"本笔"去重就是 9~18 次叠加：0.40 的薄色当场变成实心，重叠深 / 旁边浅，
    /// 肉眼就是"深浅不一的斑块"。
    #[test]
    fn one_stroke_blends_each_pixel_exactly_once() {
        unsafe {
            let (mut c, bmp) = hl_ctx(240, 120);
            let once = [0x96u8, 0xD5, 0xDE, 255];

            /* ① 直线：中段像素被 9 个方章覆盖 */
            c.draw_op(&Op::Marker(vec![(20, 40), (100, 40)], MARKER_INK, 9));
            assert_eq!(
                px(&c, 60, 40),
                once,
                "直线上被方章盖了多次的像素，值必须还是'混一次'"
            );

            /* ② 折返的一笔（出去再原路回来）：重叠处同样只许一次。
               这一笔的起终点都在 x=20，采样点 (60, 40) 被去程 + 回程共两条线段覆盖。 */
            let (mut c2, bmp2) = hl_ctx(240, 120);
            c2.draw_op(&Op::Marker(
                vec![(20, 40), (100, 40), (20, 40)],
                MARKER_INK,
                9,
            ));
            assert_eq!(
                px(&c2, 60, 40),
                once,
                "折返笔的重叠处被混了两次 —— 这就是画面上的深浅斑块"
            );
            DeleteDC(c2.mem);
            DeleteObject(bmp2);

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ---------------- ④ 橡皮擦能擦回底图 ---------------- */

    /// 涂荧光笔 → 橡皮擦过 → 像素逐字节等于 `base`（含 alpha）。
    ///
    /// 半透明是"混进 `bits`"的，`base` 一个字都没动 —— 所以橡皮擦（按 base 还原像素）
    /// 天然能擦干净。这条用例钉的就是"没人为半透明另开一条存储路径"。
    #[test]
    fn eraser_restores_the_base_under_the_highlighter() {
        unsafe {
            let (mut c, bmp) = hl_ctx(240, 120);
            /* 橡皮擦只在**已确认的选区块内**生效（块外还原 base 会把压暗层擦出亮洞） */
            c.sel = Some([0, 0, 240, 120]);
            c.areas = vec![[0, 0, 240, 120]];
            c.fill_base();

            c.draw_op(&Op::Marker(vec![(20, 40), (100, 40)], MARKER_INK, 17));
            assert_eq!(
                px(&c, 60, 40),
                [0x96, 0xD5, 0xDE, 255],
                "前置：荧光笔得真的涂上去了"
            );

            c.draw_op(&Op::Erase(vec![(60, 40)], 30));
            assert_eq!(
                px(&c, 60, 40),
                base_px(&c, 60, 40),
                "橡皮擦必须把荧光笔逐字节还原成底图（B,G,R,A 四个字节都比）"
            );
            assert_eq!(px(&c, 60, 40), [0xC8, 0xC8, 0xC8, 255], "还原后就是原色");
        }
    }

    /* ---------------- ⑤ 导出不受影响：alpha 恒 255 ---------------- */

    /// 涂满一片之后，`bits` 里**一个半透明像素都不许有**。
    ///
    /// `bits` 是 ULW 上屏的缓冲，又是 `crop_png` / `long_png` 的唯一数据源：
    /// 那里出现 alpha < 255，覆盖层会"透出桌面"，导出的 PNG 贴到别处还会二次混色。
    /// 所以这条按**逐像素扫全屏**来断言，不只查采样点。
    #[test]
    fn highlighter_never_leaves_a_half_transparent_pixel() {
        unsafe {
            let (mut c, bmp) = hl_ctx(240, 120);
            /* 横竖各一笔（交叉），笔宽拉到 41 —— 覆盖很大一片，边界都扫得到 */
            c.draw_op(&Op::Marker(vec![(20, 40), (220, 40)], MARKER_INK, 41));
            c.draw_op(&Op::Marker(vec![(120, 5), (120, 115)], MARKER_INK, 41));

            let bytes = std::slice::from_raw_parts(c.bits, (c.w * c.h * 4) as usize);
            let bad: Vec<usize> = (0..(c.w as usize) * (c.h as usize))
                .filter(|i| bytes[i * 4 + 3] != 255)
                .collect();
            assert!(
                bad.is_empty(),
                "荧光笔把 {} 个像素写成了半透明（第一个在 {}）—— bits 必须是不透明的最终结果",
                bad.len(),
                bad.first().copied().unwrap_or(0)
            );

            /* 而且那块**确实**被染了色（不是"什么都没画"混过去） */
            assert_eq!(px(&c, 60, 40), [0x96, 0xD5, 0xDE, 255], "左半（浅底）");
            assert_eq!(px(&c, 180, 40), [0x31, 0x70, 0x79, 255], "右半（深底）");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }

    /* ---------------- ⑥ 中文名 ---------------- */

    /// 主工具条上的名字必须是「荧光笔」，快捷键不动（owner 只要求改名）。
    ///
    /// `tool_label` 是**唯一**的文案来源：悬停气泡、二级条、`MORE` 面板、
    /// 键盘提示都从这里取，所以钉住它就等于钉住所有可见文案。
    #[test]
    fn the_tool_is_named_fluorescent_pen() {
        let (name, key) = tool_label(Tool::Marker);
        assert_eq!(name, "荧光笔", "owner 要求改成「荧光笔」");
        assert_eq!(key, "H", "快捷键不变");
        /* 针拆成两段：这个断言自己的源码也在下面那个 `include_str!` 里，
           写成连着的三个字会让"文件里出现过旧名"永远成立（测试自己把自己判红）。 */
        let old = concat!("记号", "笔");
        assert!(!name.contains(old), "旧名还留在 tool_label 里");
    }

    /// 整个源文件（**含注释**）不许再有旧名 —— 改漏一处就红。
    ///
    /// ⚠️ **两处例外**：`owner 的原话` 那两行（`MARKER_ALPHA` 上面 1030 一带、
    /// 本测试模块的抬头）是 owner 需求原文的**历史记录**，不是我们写的文案 ——
    /// 改它等于篡改需求出处（"当时他到底说的是什么"从此查不到）。
    /// 所以按行排除它们，其余地方一处都不许留。
    /// 这条排除只放宽"引文"这一类，**不放宽任何可见文案**：`tool_label` 的名字
    /// 由 `the_tool_is_named_fluorescent_pen` 单独钉（那条不排除任何行）。
    #[test]
    fn the_old_name_is_gone_from_the_whole_file() {
        let old = concat!("记号", "笔");
        let src = include_str!("snip_native.rs");
        let hits: Vec<(usize, &str)> = src
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.contains("owner 的原话"))
            .filter(|(_, l)| l.contains(old))
            .collect();
        assert!(
            hits.is_empty(),
            "文件里还有 {} 处旧名（第一处第 {} 行：{}）—— 可见文案与注释都要改成「荧光笔」",
            hits.len(),
            hits.first().map(|(i, _)| i + 1).unwrap_or(0),
            hits.first().map(|(_, l)| l.trim()).unwrap_or("")
        );
    }

    /* ---------------- ⑦ 默认色 ---------------- */

    /// 荧光笔的默认墨色是荧光黄，但**只在用户还没自己挑过色**时才接管。
    #[test]
    fn highlighter_defaults_to_fluorescent_yellow_without_hijacking_the_user_color() {
        unsafe {
            let (mut c, bmp) = hl_ctx(120, 80);

            /* ① 当前色还是全局默认红（= 用户没挑过色）→ 切到荧光黄 */
            c.color = DEFAULT_INK;
            c.set_tool(Tool::Marker);
            assert_eq!(
                c.color, MARKER_INK,
                "选中荧光笔时应把'还没挑过色'的默认红换成荧光黄"
            );
            assert_eq!(MARKER_INK, 0xFFE94A, "荧光黄就是 #FFE94A");

            /* ② 用户自己选的色必须留住（哪怕那不是黄） */
            c.set_tool(Tool::Rect);
            c.color = 0x00A0FF;
            c.set_tool(Tool::Marker);
            assert_eq!(c.color, 0x00A0FF, "用户自己挑的色不许被抢走");

            /* ③ 全局默认色不许跟着变（箭头 / 形状 / 文字还用红） */
            assert_eq!(DEFAULT_INK, 0xF5222D, "全局默认标注色必须还是红");

            DeleteDC(c.mem);
            DeleteObject(bmp);
        }
    }
}
