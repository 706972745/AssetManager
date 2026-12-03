#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""截图覆盖层（AMSnipNative）**真机 GUI 端到端**验收。

只给本机自测用，不进产品。纯 ctypes + PIL，零第三方依赖。

为什么要这一套：单测只能证明"函数返回了正确值"，证明不了"用户真的能看见/点到"。
owner 报的两个 bug 都属于后者：
  · 二级条上滚轮"卡住"（消息到了、分派把它吃掉了）
  · 文字输入框看不见（EDIT 是 WS_EX_LAYERED 的子窗口，压根不参与合成）
这两条在单测里都是绿的 —— 它们只在真机的像素和窗口树里才现形。

用法：
    python tools/e2e_snip_full.py               # 跑全部用例
    python tools/e2e_snip_full.py --case 6      # 只跑 6 号（可重复 --case）
    python tools/e2e_snip_full.py --list        # 列出用例
    python tools/e2e_snip_full.py --geom        # 只打印量出来的几何（排坐标错用）

坐标约定（最容易踩的坑，写在这里省得下次再踩）：
  · 本机 DPI = 125%。**本脚本全程用"覆盖层客户区物理像素"**，
    不碰 CSS/逻辑像素，也不自己乘 DPR —— 覆盖层窗口本身就是整屏物理像素
    （GetWindowRect 给 0,0,2560,1600），所以客户区坐标 == 物理像素 == 截图像素。
  · 截图舆图（PIL）用 bbox=窗口矩形，于是图像像素 (0,0) == 客户区 (0,0)，
    鼠标注入时再加回窗口原点 (ox,oy) 转屏幕坐标。
  · 判"脚本坐标错"还是"产品 bug"：坐标错的表现永远是"点了但什么都没发生"，
    所以所有失败信息都会带上"我点在哪、期望什么"。

断言只做像素 / 窗口树两类，不看"长得像不像"：
  · 像素：在已知矩形里数某颜色的像素、算两帧的差异像素数、量笔画厚度
  · 窗口：EnumWindows/EnumChildWindows（覆盖层 class=AMSnipNative、贴图窗 title=看图）、
          GetCursorInfo（指针句柄）、剪贴板 CF_DIB
"""

import argparse
import ctypes
import os
import sys
import time
import traceback
import warnings
from ctypes import wintypes

from PIL import Image, ImageChops, ImageGrab

warnings.filterwarnings('ignore', category=DeprecationWarning)

# ---------------------------------------------------------------- Win32 基座

user32 = ctypes.windll.user32
kernel32 = ctypes.windll.kernel32
gdi32 = ctypes.windll.gdi32
user32.SetProcessDPIAware()

SRC = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EVID = os.path.join(SRC, ".workbuddy", "e2e")
SHOT_DIR = os.path.join("D:\\", "AssetManager", "screenshots")

OVERLAY_CLASS = "AMSnipNative"      # snip_native.rs::cls()
MAIN_TITLE = "AssetManager"         # 主窗标题（F1 要主程序在前台才稳）
PEEK_TITLE = "看图"                 # main.rs 贴图窗 .title("看图")

VK = {
    "ctrl": 0x11, "shift": 0x10, "esc": 0x1B, "enter": 0x0D, "space": 0x20,
    "f1": 0x70, "z": 0x5A, "y": 0x59, "c": 0x43, "s": 0x53, "p": 0x50,
}
WHITE_BRUSH = 0

WS_POPUP = 0x80000000
WS_VISIBLE = 0x10000000
WS_EX_TOPMOST = 0x00000008
WS_EX_TOOLWINDOW = 0x00000080
WM_PAINT = 0x000F
WM_ERASEBKGND = 0x0014
WM_DESTROY = 0x0002
WM_CLOSE = 0x0010
WM_CHAR = 0x0102
GW_OWNER = 4


class POINT(ctypes.Structure):
    _fields_ = [("x", ctypes.c_long), ("y", ctypes.c_long)]


class RECT(ctypes.Structure):
    _fields_ = [("left", ctypes.c_long), ("top", ctypes.c_long),
                ("right", ctypes.c_long), ("bottom", ctypes.c_long)]


class CURSORINFO(ctypes.Structure):
    _fields_ = [("cbSize", wintypes.DWORD), ("flags", wintypes.DWORD),
                ("hCursor", ctypes.c_void_p), ("ptScreenPos", POINT)]


WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wintypes.HWND, ctypes.c_uint,
                             ctypes.c_size_t, ctypes.c_ssize_t)


class WNDCLASSW(ctypes.Structure):
    _fields_ = [("style", ctypes.c_uint), ("lpfnWndProc", WNDPROC),
                ("cbClsExtra", ctypes.c_int), ("cbWndExtra", ctypes.c_int),
                ("hInstance", ctypes.c_void_p), ("hIcon", ctypes.c_void_p),
                ("hCursor", ctypes.c_void_p), ("hbrBackground", ctypes.c_void_p),
                ("lpszMenuName", ctypes.c_wchar_p), ("lpszClassName", ctypes.c_wchar_p)]


class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [("biSize", wintypes.DWORD), ("biWidth", ctypes.c_long),
                ("biHeight", ctypes.c_long), ("biPlanes", wintypes.WORD),
                ("biBitCount", wintypes.WORD), ("biCompression", wintypes.DWORD),
                ("biSizeImage", wintypes.DWORD), ("biXPelsPerMeter", ctypes.c_long),
                ("biYPelsPerMeter", ctypes.c_long), ("biClrUsed", wintypes.DWORD),
                ("biClrImportant", wintypes.DWORD)]


class BITMAPINFO(ctypes.Structure):
    _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", wintypes.DWORD * 3)]


user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(RECT)]
user32.FindWindowW.restype = wintypes.HWND
user32.GetWindowLongW.restype = ctypes.c_long
# 显式声明 argtypes：64 位句柄按默认 c_int 传会截断（用例 18 要读 EDIT 的
# GWL_EXSTYLE 判断 `WS_EX_LAYERED` 在不在）
user32.GetWindowLongW.argtypes = [wintypes.HWND, ctypes.c_int]
user32.LoadCursorW.restype = ctypes.c_void_p
user32.LoadCursorW.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
user32.SendMessageW.restype = ctypes.c_ssize_t
user32.GetClipboardData.restype = ctypes.c_void_p
user32.GetClipboardData.argtypes = [ctypes.c_uint]
user32.OpenClipboard.argtypes = [ctypes.c_void_p]
user32.IsClipboardFormatAvailable.argtypes = [ctypes.c_uint]
kernel32.GlobalLock.restype = ctypes.c_void_p
kernel32.GlobalLock.argtypes = [ctypes.c_void_p]
kernel32.GlobalUnlock.argtypes = [ctypes.c_void_p]
kernel32.GetModuleHandleW.restype = ctypes.c_void_p
# 句柄是 64 位：不显式声明 argtypes 的话 ctypes 按 int 传，会 OverflowError
user32.CreateWindowExW.restype = wintypes.HWND
user32.CreateWindowExW.argtypes = [
    wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD,
    ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
    wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, ctypes.c_void_p]
user32.RegisterClassW.argtypes = [ctypes.POINTER(WNDCLASSW)]
user32.DestroyWindow.argtypes = [wintypes.HWND]
user32.DefWindowProcW.restype = ctypes.c_ssize_t
user32.DefWindowProcW.argtypes = [wintypes.HWND, ctypes.c_uint,
                                  ctypes.c_size_t, ctypes.c_ssize_t]
user32.GetDC.restype = wintypes.HDC
user32.GetDC.argtypes = [wintypes.HWND]
user32.ReleaseDC.argtypes = [wintypes.HWND, wintypes.HDC]
gdi32.SetDIBitsToDevice.argtypes = [
    wintypes.HDC, ctypes.c_int, ctypes.c_int, wintypes.DWORD, wintypes.DWORD,
    ctypes.c_int, ctypes.c_int, wintypes.UINT, wintypes.UINT,
    ctypes.c_void_p, ctypes.POINTER(BITMAPINFO), wintypes.UINT]
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT,
                                ctypes.c_size_t, ctypes.c_ssize_t]
user32.GetWindowTextLengthW.argtypes = [wintypes.HWND]
user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
user32.IsWindowVisible.argtypes = [wintypes.HWND]
user32.SetForegroundWindow.argtypes = [wintypes.HWND]
user32.ShowWindow.argtypes = [wintypes.HWND, ctypes.c_int]
user32.SetCursorPos.argtypes = [ctypes.c_int, ctypes.c_int]
user32.GetCursorInfo.argtypes = [ctypes.POINTER(CURSORINFO)]
user32.VkKeyScanW.argtypes = [ctypes.c_uint16]  # 传码点，不是 wchar 字符串


# ---------------------------------------------------------------- 基础工具

def sleep(ms):
    time.sleep(ms / 1000.0)


def win_rect(hwnd):
    r = RECT()
    user32.GetWindowRect(hwnd, ctypes.byref(r))
    return (r.left, r.top, r.right - r.left, r.bottom - r.top)


def win_text(hwnd):
    n = user32.GetWindowTextLengthW(hwnd)
    if n <= 0 or n > 4096:
        return ""
    try:
        buf = ctypes.create_unicode_buffer(n + 1)
        user32.GetWindowTextW(hwnd, buf, n + 1)
        return buf.value
    except Exception:
        return ""


def win_class(hwnd):
    try:
        buf = ctypes.create_unicode_buffer(256)
        user32.GetClassNameW(hwnd, buf, 256)
        return buf.value
    except Exception:
        return ""


def enum_windows():
    """所有顶层窗口 [(hwnd, class, title, (x,y,w,h), visible, topmost)]"""
    out = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def cb(h, _):
        try:
            ex = user32.GetWindowLongW(h, -20)  # GWL_EXSTYLE
            out.append((h, win_class(h), win_text(h), win_rect(h),
                        bool(user32.IsWindowVisible(h)), bool(ex & WS_EX_TOPMOST)))
        except Exception:
            pass  # 窗口正在销毁时读属性可能炸——跳过这个，别拖垮整个枚举
        return True

    user32.EnumWindows(cb, 0)
    return out


def enum_children(parent):
    out = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def cb(h, _):
        out.append((h, win_class(h), win_rect(h), bool(user32.IsWindowVisible(h))))
        return True

    user32.EnumChildWindows(parent, cb, 0)
    return out


def find_overlay():
    h = user32.FindWindowW(OVERLAY_CLASS, None)
    return h or 0


def wait_overlay(timeout=6.0):
    t0 = time.time()
    while time.time() - t0 < timeout:
        h = find_overlay()
        if h:
            sleep(350)          # 首帧（DIB + UpdateLayeredWindow）落定
            return h
        sleep(80)
    return 0


def wait_no_overlay(timeout=6.0):
    t0 = time.time()
    while time.time() - t0 < timeout:
        if not find_overlay():
            return True
        sleep(80)
    return False


def main_hwnd():
    return user32.FindWindowW("Tauri Window", MAIN_TITLE) or 0


def edit_text(hwnd):
    """读 Edit 里的文本。

    **不能用 GetWindowTextW**：MSDN 明确写了跨进程读*控件*文本拿不到
    （"it does not retrieve the text of a control in another application"），
    返回永远是空串 —— 我第一版就是这么误判"按键没进输入框"的。
    WM_GETTEXT 才跨进程有效。
    """
    buf = ctypes.create_unicode_buffer(4096)
    user32.SendMessageW.argtypes = [wintypes.HWND, ctypes.c_uint,
                                    ctypes.c_size_t, ctypes.c_void_p]
    user32.SendMessageW.restype = ctypes.c_ssize_t
    n = user32.SendMessageW(hwnd, 0x000D, 4095, ctypes.cast(buf, ctypes.c_void_p))
    return buf.value if n else ""


def close_peeks():
    """关掉屏幕上所有可见的贴图窗（「看图」）。

    用例 11 必须先清场：贴图窗会被**复用**（`peek reuse`），场上本来就有一张
    同尺寸贴图时，"新出现的窗口"这个判据直接失效（第一版就是这么假红的）。
    """
    n = 0
    for h, c, t, r, vis, top in enum_windows():
        if vis and t == PEEK_TITLE:
            user32.PostMessageW(h, WM_CLOSE, 0, 0)
            n += 1
    if n:
        sleep(700)
    return n


def edit_windows(overlay):
    """当前所有文字输入框窗口（老版是覆盖层的 Edit 子窗口，修好后可能是顶层弹窗）。"""
    out = []
    for h, cls, r, vis in enum_children(overlay):
        if cls.lower() == "edit":
            out.append((h, r, vis, "child"))
    for h, cls, title, r, vis, _ in enum_windows():
        if cls.lower() == "edit":
            out.append((h, r, vis, "top"))
    return out


def cursor_handle():
    ci = CURSORINFO()
    ci.cbSize = ctypes.sizeof(CURSORINFO)
    if not user32.GetCursorInfo(ctypes.byref(ci)):
        return 0
    return ci.hCursor or 0


IDC_IBEAM, IDC_CROSS = 32513, 32515


def sys_cursor(res):
    """系统共享光标的句柄（`LoadCursorW(0, IDC_*)`）。

    `GetCursorInfo` 给的就是这个共享句柄（同一个值全系统一致），所以可以**直接
    比大小** —— 不用靠"三个状态互不相同"这种相对判据。实测本机
    IBEAM=0x10005 / CROSS=0x10009 / 箭头=0x10003。
    """
    return user32.LoadCursorW(None, ctypes.c_void_p(res)) or 0


# ---------------------------------------------------------------- 输入注入

def move(x, y):
    user32.SetCursorPos(int(x), int(y))


def mouse_down():
    user32.mouse_event(0x0002, 0, 0, 0, 0)


def mouse_up():
    user32.mouse_event(0x0004, 0, 0, 0, 0)


def click(x, y, settle=0.45):
    move(x, y)
    sleep(150)
    mouse_down()
    sleep(60)
    mouse_up()
    sleep(int(settle * 1000))


def drag(x1, y1, x2, y2, steps=12, settle=0.5):
    move(x1, y1)
    sleep(180)
    mouse_down()
    sleep(100)
    for i in range(1, steps + 1):
        move(x1 + (x2 - x1) * i / steps, y1 + (y2 - y1) * i / steps)
        sleep(22)
    sleep(90)
    mouse_up()
    sleep(int(settle * 1000))


def polyline(pts, steps=8, settle=0.5):
    """沿着一串点按下拖动（铅笔/橡皮这类要"笔迹"的）"""
    move(pts[0][0], pts[0][1])
    sleep(180)
    mouse_down()
    sleep(100)
    for a, b in zip(pts, pts[1:]):
        for i in range(1, steps + 1):
            move(a[0] + (b[0] - a[0]) * i / steps, a[1] + (b[1] - a[1]) * i / steps)
            sleep(22)
    sleep(90)
    mouse_up()
    sleep(int(settle * 1000))


def wheel(x, y, notches, settle=0.3):
    """在 (x,y) 处滚轮。notches > 0 = 向上。

    `settle` 默认 0.3s，但「线宽 N」胶囊只活 900ms（`WIDTH_NOTICE_MS`）——
    要抓它就得把 settle 调到 0，滚完立刻 park+抓图。
    """
    move(x, y)
    sleep(160)
    delta = 120 if notches > 0 else -120
    for _ in range(abs(notches)):
        user32.mouse_event(0x0800, 0, 0, delta, 0)
        sleep(30)
    sleep(int(settle * 1000))


def key_tap(vk, hold=0.05, settle=0.35):
    user32.keybd_event(vk, 0, 0, 0)
    sleep(int(hold * 1000))
    user32.keybd_event(vk, 0, 2, 0)
    sleep(int(settle * 1000))


def key_combo(mod, vk, settle=0.4):
    user32.keybd_event(mod, 0, 0, 0)
    sleep(40)
    user32.keybd_event(vk, 0, 0, 0)
    sleep(50)
    user32.keybd_event(vk, 0, 2, 0)
    sleep(30)
    user32.keybd_event(mod, 0, 2, 0)
    sleep(int(settle * 1000))


def type_ascii(s):
    """真键盘事件打 ASCII（大写走 Shift）。"""
    for ch in s:
        if ch == " ":
            key_tap(VK["space"], settle=0.05)
            continue
        vk_scan = user32.VkKeyScanW(ord(ch))
        vk = vk_scan & 0xFF
        shift = (vk_scan >> 8) & 0xFF
        if shift & 1:
            user32.keybd_event(VK["shift"], 0, 0, 0)
            sleep(20)
        user32.keybd_event(vk, 0, 0, 0)
        sleep(25)
        user32.keybd_event(vk, 0, 2, 0)
        if shift & 1:
            sleep(20)
            user32.keybd_event(VK["shift"], 0, 2, 0)
        sleep(45)


def type_unicode(hwnd, s):
    """中文没有输入法可用 → 直接 WM_CHAR 给 EDIT（ASCII 仍走真键盘）。"""
    for ch in s:
        user32.SendMessageW(hwnd, WM_CHAR, ord(ch), 1)
        sleep(40)


# ---------------------------------------------------------------- 剪贴板

CF_DIB, CF_DIBV5 = 8, 17


def clip_seq():
    return user32.GetClipboardSequenceNumber()


def clip_dib_size():
    """剪贴板里图片的 (w,h)；没有图 → None。"""
    for _ in range(12):
        if user32.OpenClipboard(0):
            break
        sleep(60)
    else:
        raise CaseFail("剪贴板一直被别的程序占着，读不到（不是产品 bug）")
    try:
        for fmt in (CF_DIB, CF_DIBV5):
            if not user32.IsClipboardFormatAvailable(fmt):
                continue
            h = user32.GetClipboardData(fmt)
            if not h:
                continue
            p = kernel32.GlobalLock(ctypes.c_void_p(h))
            if not p:
                continue
            try:
                hdr = BITMAPINFOHEADER.from_address(p)
                return (abs(hdr.biWidth), abs(hdr.biHeight))
            finally:
                kernel32.GlobalUnlock(ctypes.c_void_p(h))
        return None
    finally:
        user32.CloseClipboard()


# ---------------------------------------------------------------- 像素断言

TOL = 10


def crop(img, rect):
    x, y, w, h = rect
    return img.crop((x, y, x + w, y + h)).convert("RGB")


def diff_stats(a, b, rect, tol=TOL):
    """两帧在 rect 内的 (差异像素数, 差异包围盒(绝对坐标或 None))。"""
    A, B = crop(a, rect), crop(b, rect)
    d = ImageChops.difference(A, B)
    r, g, bl = d.split()
    m = ImageChops.lighter(ImageChops.lighter(r, g), bl)
    mask = m.point(lambda v: 255 if v > tol else 0)
    n = mask.histogram()[255]
    bb = mask.getbbox()
    if bb:
        bb = (bb[0] + rect[0], bb[1] + rect[1], bb[2] - bb[0], bb[3] - bb[1])
    return n, bb


def count_near(img, rect, color, tol=12):
    """rect 内与 color 各通道差 ≤ tol 的像素数。"""
    A = crop(img, rect)
    C = Image.new("RGB", A.size, color)
    d = ImageChops.difference(A, C)
    r, g, bl = d.split()
    m = ImageChops.lighter(ImageChops.lighter(r, g), bl)
    mask = m.point(lambda v: 255 if v <= tol else 0)
    return mask.histogram()[255]


def count_pred(img, rect, pred):
    """rect 内满足 pred(r,g,b) 的像素数（小区域用，慢一点但直观）。"""
    A = crop(img, rect)
    return sum(1 for p in A.getdata() if pred(p))


def bbox_near(img, rect, color, tol=12):
    """rect 内"接近 color"的像素的包围盒（绝对坐标）；没有 → None。"""
    A = crop(img, rect)
    C = Image.new("RGB", A.size, color)
    d = ImageChops.difference(A, C)
    r, g, bl = d.split()
    m = ImageChops.lighter(ImageChops.lighter(r, g), bl)
    mask = m.point(lambda v: 255 if v <= tol else 0)
    bb = mask.getbbox()
    if not bb:
        return None
    return (bb[0] + rect[0], bb[1] + rect[1], bb[2] - bb[0], bb[3] - bb[1])


def mean_luma(img, rect=None):
    im = img if rect is None else crop(img, rect)
    h = im.convert("L").histogram()
    total = sum(h)
    return sum(i * c for i, c in enumerate(h)) / max(1, total)


def thickness_at(img, x, y0, y1, color, tol=40):
    """在 x 这一列、y0..y1 内数"接近 color"的连续像素数 = 笔画厚度。"""
    n = 0
    best = 0
    for y in range(y0, y1):
        p = img.getpixel((x, y))
        if max(abs(p[0] - color[0]), abs(p[1] - color[1]), abs(p[2] - color[2])) <= tol:
            n += 1
            best = max(best, n)
        else:
            n = 0
    return best


def thickness_changed(a, b, x, y0, y1, tol=18):
    """在 x 这一列、y0..y1 内数"与落笔前那一帧不同"的连续行数 = 笔画厚度。

    与 `thickness_at`（按颜色匹配）的分工：记号笔是 **55% 半透明**，
    落笔后颜色 = 0.55×墨色 + 0.45×底图 —— 底图在变（棋盘格 / 白底 / 已画的字），
    根本没有一个稳定的"笔画颜色"可以拿去匹配。改成"两帧之差"就与底图无关了。
    """
    best = run = 0
    for y in range(y0, y1):
        pa, pb = a.getpixel((x, y)), b.getpixel((x, y))
        if max(abs(pa[i] - pb[i]) for i in range(3)) > tol:
            run += 1
            best = max(best, run)
        else:
            run = 0
    return best


# ---------------------------------------------------------------- 几何模型（照抄 snip_native.rs）

SCREEN_W, SCREEN_H = user32.GetSystemMetrics(0), user32.GetSystemMetrics(1)

BTN_W, SEP_W, BAR_H, SUB_H, SUB_DY = 40, 5, 40, 40, 4
COPY_MORE_W = 14

# BAR 16 格（顺序一个不差；第 16 格「更多」是 AM-0007 加的扩展工具入口）
BAR_KINDS = ["rect", "arrow", "pen", "marker", "mosaic", "text", "eraser",
             "sep", "undo", "redo", "sep", "cancel", "pin", "save", "copy", "more"]
BAR_LABEL = {"rect": "形状", "arrow": "箭头", "pen": "铅笔", "marker": "记号笔",
             "mosaic": "马赛克", "text": "文字", "eraser": "橡皮擦", "sep": "分隔",
             "undo": "撤销", "redo": "重做", "cancel": "取消", "pin": "贴图",
             "save": "保存", "copy": "复制", "more": "更多"}

SUB_W_TABLE = {
    "Tip": 40, "Sep": 5, "Fill": 40, "Shape": 40, "AS0": 54, "AS1": 40,
    "MosaicCell": 32, "Slider": 83, "Value": 22, "Bold": 40, "Italic": 40,
    "SizeA": 40, "Font": 173, "FontSize": 71, "Swatch": 30, "Palette": 158,
}

SUB_KINDS = {
    "rect": ["Tip", "Fill", "Sep", "ShapeR", "ShapeE", "Sep", "Swatch", "Palette"],
    "arrow": ["Tip", "Sep", "AS0", "AS1", "Sep", "Swatch", "Palette"],
    "pen": ["Tip", "Sep", "Swatch", "Palette"],
    "marker": ["Tip", "Fill", "Sep", "Swatch", "Palette"],
    "mosaic": ["Tip", "Fill", "Sep", "MosaicCell", "Slider", "Value"],
    "text": ["Bold", "Italic", "SizeA", "Sep", "Font", "FontSize", "Swatch", "Palette"],
    "eraser": ["Tip", "Fill"],
}

# 二级条总宽（= 各格宽 + sub_gap），来自代码；用例 4 拿真机像素去比
SUB_EXPECT_W = {"rect": 370, "arrow": 344, "pen": 241, "marker": 281,
                "mosaic": 246, "text": 577, "eraser": 80}

PALETTE = [0x000000, 0x7F7F7F, 0x880015, 0xED1C24, 0xFF7F27, 0xFFF200, 0x22B14C,
           0x00A2E8, 0x3F48CC, 0xA349A4,
           0xFFFFFF, 0xC3C3C3, 0xB97A57, 0xFFAEC9, 0xFFC90E, 0xEFE4B0, 0xB5E61D,
           0x99D9EA, 0x7092BE, 0xC8BFE7]

TEXT_SIZES = [4, 6, 8, 12, 16, 20, 24, 32]


def text_px(sel):
    return 8 + TEXT_SIZES[min(sel, 7)] * 6


def bar_rect(sel, ox=0, oy=0):
    sx, sy, sw, sh = sel
    bw = sum(SEP_W if k == "sep" else BTN_W for k in BAR_KINDS)
    by = sy + sh + 8 if sy + sh + 8 + BAR_H + 6 < SCREEN_H - oy else max(4, sy - BAR_H - 8)
    bx = sx + sw // 2 - bw // 2
    bx = max(4, min(SCREEN_W - ox - bw - 4, bx))
    return (bx, by, bw, BAR_H)


def bar_cell_rect(bar, idx):
    x = bar[0]
    for i, k in enumerate(BAR_KINDS):
        w = SEP_W if k == "sep" else BTN_W
        if i == idx:
            return (x, bar[1], w, bar[3])
        x += w
    raise KeyError(idx)


def bar_cell_center(bar, idx):
    r = bar_cell_rect(bar, idx)
    return (r[0] + r[2] // 2, r[1] + r[3] // 2)


def sub_gap(prev, cur):
    def base(k):
        if k == "Sep":
            return "Sep"
        if k in ("ShapeR", "ShapeE"):
            return "Shape"
        if k in ("AS0", "AS1"):
            return "ArrowStyle"
        return k
    p, c = base(prev), base(cur)
    if c == "Sep":
        return 0
    if p == "Sep":
        return 4
    if p == "Swatch" or c == "Swatch":
        return 4
    if p == "MosaicCell" or c == "MosaicCell":
        return 10
    if p == "Slider" or c == "Slider":
        return 10
    if p == "Font" or c == "FontSize":
        return 8
    if p == "Fill":
        return 4
    return 0


def sub_items(tool):
    """[(kind, (dx, 0, w, SUB_H)), ...], total_w —— 与 Rust 的 subbar_items() 同源"""
    out, x, prev = [], 0, None
    for k in SUB_KINDS[tool]:
        if prev is not None:
            x += sub_gap(prev, k)
        w = SUB_W_TABLE[k if k in SUB_W_TABLE else ("AS0" if k == "AS0" else
                                                   "AS1" if k == "AS1" else "Shape")]
        out.append((k, (x, 0, w, SUB_H)))
        x += w
        prev = k
    return out, x


def sub_rect(tool, bar):
    _, w = sub_items(tool)
    x = max(4, min(SCREEN_W - w - 4, bar[0]))
    by = bar[1] + bar[3] + SUB_DY
    y = by if by + SUB_H + 4 <= SCREEN_H else max(4, bar[1] - SUB_DY - SUB_H)
    return (x, y, w, SUB_H)


def sub_cell(tool, bar, kind):
    items, _ = sub_items(tool)
    sb = sub_rect(tool, bar)
    for k, (dx, dy, w, h) in items:
        if k == kind:
            return (sb[0] + dx, sb[1] + dy, w, h)
    raise KeyError(kind)


def sub_cell_center(tool, bar, kind):
    r = sub_cell(tool, bar, kind)
    return (r[0] + r[2] // 2, r[1] + r[3] // 2)


def palette_cell_center(pal_rect, index):
    """色板整块里第 index 个色块的中心（格 14、缝 2、垂直居中）。"""
    row, col = index // 10, index % 10
    oy = (pal_rect[3] - 30) // 2
    return (pal_rect[0] + col * 16 + 7, pal_rect[1] + oy + row * 16 + 7)


BAR_EDGE_LIGHT = (32, 128, 240)     # #2080F0
BAR_EDGE_DARK = (70, 70, 63)        # #46463F
PANEL_BG_LIGHT = (242, 242, 242)    # #F2F2F2
ACCENT_LIGHT = (32, 128, 240)
DEFAULT_RED = (0xF5, 0x22, 0x2D)


# ---------------------------------------------------------------- 测试背景（自绘图案窗）

class Backdrop:
    """全屏自绘图案窗，垫在覆盖层底下。

    为什么需要：真机上"选中区域里是什么"取决于桌面上恰好开着什么，
    那样写出来的断言就是"看运气"。这一层给两块确定的底：
      · 左半屏  6px 棋盘格（深蓝 / 橄榄绿）—— 马赛克/模糊/橡皮都有肉眼可量的变化，
                红线画上去不会和底色混淆；**刻意不含纯白**：四角把手是纯白 9×9，
                底色里要是也有 255 就分不出"把手画出来了没有"；
      · 右半屏  纯白        —— owner 报的"白底白框"必须在这块上才复现得出来。
    它是 WS_EX_TOPMOST，但覆盖层是后建的，所以永远压在它上面。
    """

    CLS = "AMe2eBackdrop__"
    C_A = (16, 32, 96)      # 棋盘深蓝
    C_B = (40, 180, 90)     # 棋盘橄榄绿（与默认红笔 245,34,45 差得远）

    def __init__(self):
        self.hwnd = 0
        self._proc = WNDPROC(self._wndproc)
        self._bmp = None
        self._bmi = None

    def _build_pattern(self, w, h):
        px = bytearray(w * h * 3)
        half = w // 2
        # DIB 是 BGR 序：这里直接把 (B,G,R) 写进去
        a = bytes((self.C_A[2], self.C_A[1], self.C_A[0]))
        b = bytes((self.C_B[2], self.C_B[1], self.C_B[0]))
        white = b"\xff\xff\xff"
        for y in range(h):
            row = y * w * 3
            for x in range(0, half):
                c = a if ((x // 6) + (y // 6)) % 2 == 0 else b
                o = row + x * 3
                px[o:o + 3] = c
            px[row + half * 3: row + w * 3] = white * (w - half)
        self._bmp = ctypes.create_string_buffer(bytes(px), len(px))
        self._bmi = BITMAPINFO()
        self._bmi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
        self._bmi.bmiHeader.biWidth = w
        self._bmi.bmiHeader.biHeight = -h
        self._bmi.bmiHeader.biPlanes = 1
        self._bmi.bmiHeader.biBitCount = 24
        self._bmi.bmiHeader.biCompression = 0

    def _paint(self, hwnd):
        if self._bmp is None:
            return
        hdc = user32.GetDC(hwnd)
        gdi32.SetDIBitsToDevice(hdc, 0, 0, SCREEN_W, SCREEN_H, 0, 0, 0,
                                SCREEN_H, self._bmp, ctypes.byref(self._bmi), 0)
        user32.ReleaseDC(hwnd, hdc)

    def _wndproc(self, hwnd, msg, wparam, lparam):
        if msg == WM_ERASEBKGND:
            # 这里就把整屏画满：只挂 WM_PAINT 的话首次显示拿不到 WM_PAINT
            # （返回 1 = "我自己擦了"，系统就把更新区域清掉，不再发 WM_PAINT）
            self._paint(hwnd)
            return 1
        if msg == WM_PAINT:
            self._paint(hwnd)
            return 0
        if msg == WM_DESTROY:
            return 0
        return user32.DefWindowProcW(hwnd, msg, wparam, lparam)

    def show(self):
        hinst = kernel32.GetModuleHandleW(None)
        wc = WNDCLASSW()
        wc.style = 0
        wc.lpfnWndProc = self._proc
        wc.hInstance = hinst
        wc.hbrBackground = 0
        wc.lpszClassName = self.CLS
        user32.RegisterClassW(ctypes.byref(wc))
        self._build_pattern(SCREEN_W, SCREEN_H)
        h = user32.CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                                   self.CLS, "e2e-backdrop", WS_POPUP | WS_VISIBLE,
                                   0, 0, SCREEN_W, SCREEN_H, 0, 0, hinst, None)
        if not h:
            raise CaseFail("自绘背景窗建不起来（脚本问题，不是产品 bug）")
        self.hwnd = h
        sleep(320)
        return self

    def close(self):
        if self.hwnd:
            user32.DestroyWindow(self.hwnd)
            self.hwnd = 0
            sleep(200)


# ---------------------------------------------------------------- 会话

DRAW_SEL = (200, 300, 780, 600)      # 左半屏棋盘格里
TEXT_SEL = (1400, 300, 700, 500)     # 右半屏纯白里
PARK = (2150, 150)                   # 采样前统一把鼠标停这儿（放大镜/窗口高亮位置固定）


class CaseFail(Exception):
    pass


class Session:
    """一次截图会话：背景窗 → F1 → 拖出选区 → 交回控制 → 退出时收干净。"""

    def __init__(self, sel, backdrop=True):
        self.sel = sel
        self.backdrop = Backdrop() if backdrop else None
        self.hwnd = 0
        self.ox = self.oy = 0

    def __enter__(self):
        if self.backdrop:
            self.backdrop.show()
        m = main_hwnd()
        if m:
            user32.ShowWindow(m, 9)
            user32.SetForegroundWindow(m)
            sleep(350)
        key_tap(VK["f1"], settle=0.1)
        self.hwnd = wait_overlay()
        if not self.hwnd:
            raise CaseFail("按下 F1 后 6s 内没有出现覆盖层窗口（class=AMSnipNative）——"
                           "要么热键被别的软件抢了，要么 snip_native_busy 卡住")
        self.ox, self.oy, w, h = win_rect(self.hwnd)
        if w != SCREEN_W or h != SCREEN_H:
            raise CaseFail(f"覆盖层不是整屏：{(self.ox, self.oy, w, h)}，"
                           f"屏幕 {SCREEN_W}x{SCREEN_H} —— 坐标约定失效，先修脚本")
        sx, sy, sw, sh = self.sel
        drag(sx + self.ox, sy + self.oy, sx + sw + self.ox, sy + sh + self.oy)
        sleep(400)
        return self

    def __exit__(self, *exc):
        try:
            self.esc_until_closed()
        finally:
            if self.backdrop:
                self.backdrop.close()

    def esc_until_closed(self, tries=6):
        for _ in range(tries):
            if not find_overlay():
                return
            key_tap(VK["esc"], settle=0.3)
        # 兜底：别把覆盖层留在屏幕上挡住后面所有用例
        h = find_overlay()
        if h:
            user32.PostMessageW(h, WM_CLOSE, 0, 0)
            sleep(500)
        if find_overlay():
            raise CaseFail("Esc 关不掉覆盖层（残留窗口），后续用例无法进行")

    # -- 截图（永远先 park，保证放大镜/窗口高亮位置一致）
    def grab(self, park=True):
        if park:
            self.park()
        return ImageGrab.grab(bbox=(self.ox, self.oy, self.ox + SCREEN_W,
                                    self.oy + SCREEN_H), all_screens=True)

    def park(self):
        move(PARK[0] + self.ox, PARK[1] + self.oy)
        sleep(260)

    def shot(self, name):
        img = self.grab()
        path = os.path.join(EVID, name + ".png")
        img.save(path)
        return img, path

    # -- 坐标换算
    def s(self, x, y):
        return (x + self.ox, y + self.oy)

    def bar(self):
        return bar_rect(self.sel, self.ox, self.oy)

    def move_px(self, x, y, settle=0.25):
        move(x + self.ox, y + self.oy)
        sleep(int(settle * 1000))

    def click_px(self, x, y, settle=0.45):
        click(x + self.ox, y + self.oy, settle)

    def click_bar(self, tool, settle=0.5):
        cx, cy = bar_cell_center(self.bar(), BAR_KINDS.index(tool))
        self.click_px(cx, cy, settle)
        return (cx, cy)

    def drag_px(self, x1, y1, x2, y2, **kw):
        drag(x1 + self.ox, y1 + self.oy, x2 + self.ox, y2 + self.oy, **kw)

    def poly_px(self, pts, **kw):
        polyline([(x + self.ox, y + self.oy) for x, y in pts], **kw)

    def wheel_px(self, x, y, n, settle=0.3):
        wheel(x + self.ox, y + self.oy, n, settle)

    def sub(self, tool):
        return sub_rect(tool, self.bar())

    def click_sub(self, tool, kind, settle=0.5):
        cx, cy = sub_cell_center(tool, self.bar(), kind)
        self.click_px(cx, cy, settle)
        return (cx, cy)

    def measure_sub_width(self, tool):
        """真机量二级条宽度：中线上找 1px 描边（#2080F0 / #46463F）的最左与最右。"""
        sb = self.sub(tool)
        img = self.grab()
        y = sb[1] + sb[3] // 2
        best = None
        for color in (BAR_EDGE_LIGHT, BAR_EDGE_DARK):
            xs = [x for x in range(max(0, sb[0] - 20), min(SCREEN_W, sb[0] + sb[2] + 40))
                  if img.getpixel((x, y)) == color]
            if len(xs) >= 2:
                best = (min(xs), max(xs), color)
                break
        if not best:
            raise CaseFail(f"{tool}: 二级条中线 y={y} 上找不到描边像素"
                           f"（期望 x≈{sb[0]}..{sb[0] + sb[2]}）—— 二级条没画出来")
        lo, hi, color = best
        return (lo + 1, hi - lo - 1, sb[1], sb[3]), color

    def editor_rect(self):
        eds = edit_windows(self.hwnd)
        for h, r, vis, kind in eds:
            if vis and r[2] > 60:
                return (r[0] - self.ox, r[1] - self.oy, r[2], r[3]), h, kind
        return None, 0, None


def need(cond, msg):
    if not cond:
        raise CaseFail(msg)


# ---------------------------------------------------------------- 用例

CASES = []


def case(cid, name):
    def deco(fn):
        CASES.append((cid, name, fn))
        return fn
    return deco


# ---- 1 进入 / 退出 -------------------------------------------------------
@case(1, "进入/退出：F1 覆盖层遮罩生效，Esc 回到桌面")
def case_01():
    """校准口径（第一版踩过坑）：亮度基线必须用「自绘背景窗」自己，不能用桌面——
    F1 按下时背景窗已经盖住了桌面，遮罩压暗的是背景窗。
    45% 压暗 = 遮罩后亮度 ≈ 背景 × 0.55（实测 166 × 0.55 ≈ 91.5）。"""
    img0 = ImageGrab.grab(bbox=(0, 0, SCREEN_W, SCREEN_H), all_screens=True)
    b0 = mean_luma(img0)
    bd = Backdrop()
    bd.show()
    bg_luma = mean_luma(ImageGrab.grab(bbox=(0, 0, SCREEN_W, SCREEN_H), all_screens=True))
    try:
        m = main_hwnd()
        if m:
            user32.ShowWindow(m, 9)
            user32.SetForegroundWindow(m)
            sleep(350)
        key_tap(VK["f1"], settle=0.1)
        hwnd = wait_overlay()
        need(hwnd, "按下 F1 后 6s 内没有出现覆盖层窗口（class=AMSnipNative）")
        ox, oy, w, h = win_rect(hwnd)
        need(w == SCREEN_W and h == SCREEN_H,
             f"覆盖层不是整屏：{(ox, oy, w, h)}，屏幕 {SCREEN_W}x{SCREEN_H}")
        sel = (1650, 400, 700, 500)                # 白底区
        # 还没框选 → 主条不该出现（在它将来会出现的位置上找蓝色描边）
        img1 = ImageGrab.grab(bbox=(0, 0, SCREEN_W, SCREEN_H), all_screens=True)
        bar = bar_rect(sel, ox, oy)
        n = count_near(img1, (bar[0], bar[1], bar[2], bar[3]), ACCENT_LIGHT, 6)
        need(n < 20, f"还没框选，主条就画出来了（{n} 个 #2080F0 像素 @ {bar}）")
        drag(ox + sel[0], oy + sel[1], ox + sel[0] + sel[2], oy + sel[1] + sel[3])
        sleep(400)
        img1 = ImageGrab.grab(bbox=(0, 0, SCREEN_W, SCREEN_H), all_screens=True)
        b1 = mean_luma(img1)
        expect = bg_luma * 0.55
        need(abs(b1 - expect) / expect < 0.12,
             f"遮罩没生效：压暗后 {b1:.1f}，期望 ≈ 背景 {bg_luma:.1f} × 0.55 = {expect:.1f}")
        img1.save(os.path.join(EVID, "case01-overlay.png"))
        key_tap(VK["esc"], settle=0.4)
        if find_overlay():
            key_tap(VK["esc"], settle=0.4)
        need(not find_overlay(), "Esc 之后覆盖层窗口还在")
    finally:
        bd.close()
    img2 = ImageGrab.grab(bbox=(0, 0, SCREEN_W, SCREEN_H), all_screens=True)
    b2 = mean_luma(img2)
    need(abs(b2 - b0) / max(1.0, b0) < 0.10,
         f"Esc 退出后没回到桌面原样：亮度 {b2:.1f} vs 进入前 {b0:.1f}"
         f"（阈值 10%：只抓『遮罩残留』这种粗大故障；桌面窗口摆放的微小变化不管）")
    img2.save(os.path.join(EVID, "case01-exit.png"))
    return f"背景 {bg_luma:.1f} → 遮罩后 {b1:.1f}（{b1 / bg_luma:.0%}，期望 55%）→ 恢复 {b2:.1f}"


# ---- 2 框选 --------------------------------------------------------------
@case(2, "框选：2px 边框 + 四角白把手 + 尺寸标签 + 8 个把手命中")
def case_02():
    with Session(DRAW_SEL) as s:
        sx, sy, sw, sh = s.sel
        img = s.grab()
        s.shot("case02-select")
        # 边框色先量出来（浅/深主题不一样），再用它当中性参照
        # 2px 框是 pframe 画的：每条边落在"矩形线 ±1px"上（pline 的 lw×lw 方块都在线的左上侧）
        probe = img.getpixel((sx + sw // 2, sy))
        need(max(abs(probe[0] - ACCENT_LIGHT[0]), abs(probe[1] - ACCENT_LIGHT[1]),
                 abs(probe[2] - ACCENT_LIGHT[2])) <= 24,
             f"选区上边 y={sy} 处的像素 {probe} 不是强调色 {ACCENT_LIGHT}"
             f"（期望 2px 蓝框；我采样的是客户区 ({sx + sw // 2},{sy})）")
        for name, rect in (
            ("上边", (sx + sw // 2 - 40, sy - 2, 80, 4)),
            ("下边", (sx + sw // 2 - 40, sy + sh - 2, 80, 4)),
            ("左边", (sx - 2, sy + sh // 2 - 40, 4, 80)),
            ("右边", (sx + sw - 2, sy + sh // 2 - 40, 4, 80)),
        ):
            n = count_near(img, rect, probe, 24)
            need(n >= 100, f"选区{name}没有画出来（{rect} 内只有 {n} 个边框色像素，期望 ≥100）")
        # 四角把手：9×9（1px 强调色描边 + 7×7 纯白），白色压在任意内容上都认得出
        for name, (cx, cy) in (("左上", (sx, sy)), ("右上", (sx + sw, sy)),
                               ("左下", (sx, sy + sh)), ("右下", (sx + sw, sy + sh))):
            # 把手 = 9×9 白底 + 1px 强调色描边；实测盒高 10（pfill/pframe 的闭开区间差 1），
            # 所以用 11×11 的窗口去量，两种取值都容得下
            box = (cx - 5, cy - 5, 11, 11)
            white = count_pred(img, box, lambda p: p[0] >= 250 and p[1] >= 250 and p[2] >= 250)
            need(white >= 45, f"{name}角把手不是白色实心（{box} 内纯白像素 {white}，期望 ≥45）")
            ring = count_near(img, box, probe, 28)
            need(ring >= 20, f"{name}角把手外圈没有强调色描边（11×11 内 {ring} 个，期望 ≥20）")
        # 尺寸标签：选区左上方的浅色卡片（#F2F2F2）+ 卡片里的深色文字
        lab_zone = (sx - 6, max(0, sy - 84), 300, 84)
        card = bbox_near(img, lab_zone, PANEL_BG_LIGHT, 8)
        need(card is not None, f"尺寸标签卡片没出现（{lab_zone} 内找不到 #F2F2F2 像素）")
        need(card[2] * card[3] >= 900,
             f"尺寸标签太小：{card}（期望 ≥900 平方像素的浅色卡片，扫的是 {lab_zone}）")
        inner = (card[0] + 4, card[1] + 4, card[2] - 8, card[3] - 8)
        ink = count_pred(img, inner, lambda p: max(p) < 110)
        need(ink >= 15, f"尺寸标签里没有字（卡片 {card} 内只有 {ink} 个深色像素，期望 ≥15）")
        # 8 个把手命中：四种角的指针两两呼应、边中点与角各不相同
        cur = {}
        for name, (px, py) in (("TL", (sx, sy)), ("TR", (sx + sw, sy)),
                               ("BL", (sx, sy + sh)), ("BR", (sx + sw, sy + sh)),
                               ("T", (sx + sw // 2, sy)), ("B", (sx + sw // 2, sy + sh)),
                               ("L", (sx, sy + sh // 2)), ("R", (sx + sw, sy + sh // 2))):
            move(px + s.ox, py + s.oy)
            sleep(230)
            cur[name] = cursor_handle()
        need(cur["TL"] == cur["BR"] != 0, f"左上/右下角指针应同一形状：{cur}")
        need(cur["TR"] == cur["BL"] != 0, f"右上/左下角指针应同一形状：{cur}")
        need(cur["TL"] != cur["TR"], f"两组对角指针一样（{cur['TL']}），角的朝向没区分")
        need(cur["T"] == cur["B"] != 0, f"上/下边中点指针应同一形状：{cur}")
        need(cur["L"] == cur["R"] != 0, f"左/右边中点指针应同一形状：{cur}")
        need(len({cur["TL"], cur["TR"], cur["T"], cur["L"]}) == 4,
             f"角/边指针没有 4 种（8 个把手命中区没做全）：{cur}")
        return f"边框 {probe} / 四角白把手 OK / 标签卡 {card} 字 {ink}px / 8 个命中区 4 种指针"


# ---- 3 七个绘图工具 ------------------------------------------------------
DRAW_ACTIONS = {
    "rect":   ("drag", (300, 400, 500, 520)),
    "arrow":  ("drag", (300, 600, 520, 700)),
    "pen":    ("poly", [(600, 400), (650, 440), (700, 400), (750, 440)]),
    "marker": ("drag", (600, 600, 850, 660)),
    "mosaic": ("drag", (300, 760, 520, 830)),
    "text":   ("text", (620, 780)),
}


@case(3, "七个绘图工具：形状/箭头/铅笔/记号笔/马赛克/文字/橡皮擦 各自真的画出像素")
def case_03():
    bad = []
    with Session(DRAW_SEL) as s:
        for tool, (how, arg) in DRAW_ACTIONS.items():
            s.click_bar(tool)
            before = s.grab()
            if how == "drag":
                x1, y1, x2, y2 = arg
                s.drag_px(x1, y1, x2, y2)
                rect = (min(x1, x2) - 14, min(y1, y2) - 14, abs(x2 - x1) + 28, abs(y2 - y1) + 28)
            elif how == "poly":
                s.poly_px(arg)
                xs = [p[0] for p in arg]
                ys = [p[1] for p in arg]
                rect = (min(xs) - 14, min(ys) - 14, max(xs) - min(xs) + 28, max(ys) - min(ys) + 28)
            else:  # text
                cx, cy = arg
                s.click_px(cx, cy, settle=0.6)
                ed, eh, kind = s.editor_rect()
                need(ed is not None, f"{tool}: 点下去没出现输入框窗口（点在客户区 {(cx, cy)}）")
                # 这里只用 WM_CHAR（直接投给 Edit，与焦点无关）：
                # "真按键能不能进输入框"是 case 7 的活，别把两个缺陷混成一条
                type_unicode(eh, "ABC测试")
                sleep(200)
                key_tap(VK["enter"], settle=0.7)
                rect = (cx - 14, cy - 20, 360, 80)
            after = s.grab()
            n, bb = diff_stats(before, after, rect)
            s.shot(f"case03-{tool}")
            if n < 40:
                bad.append(f"{tool}: 在 {rect} 内只变了 {n} 个像素（期望 ≥40）")
            # 选区外不许有变化（只有"画在选择区里"才是对的）
            out = (1400, 200, 500, 500)
            n2, bb2 = diff_stats(before, after, out)
            if n2 != 0:
                bad.append(f"{tool}: 选区外 {out} 变了 {n2} 个像素（bb={bb2}）")
            # 撤掉这一笔，让每个工具都在同一张干净画布上验
            s.click_px(*bar_cell_center(s.bar(), BAR_KINDS.index("undo")))
        # 橡皮擦：先画一笔，再沿笔迹擦回底色
        s.click_bar("pen")
        s.drag_px(600, 860, 900, 860, settle=0.4)
        base_ref = s.grab()
        s.click_bar("eraser")
        s.poly_px([(600, 860), (750, 860), (900, 860)])
        after = s.grab()
        n, bb = diff_stats(base_ref, after, (580, 830, 340, 60))
        s.shot("case03-eraser")
        if n < 100:
            bad.append(f"eraser: 沿笔迹擦过后只变了 {n} 个像素（期望 ≥100）")
        s.click_px(*bar_cell_center(s.bar(), BAR_KINDS.index("undo")))
    need(not bad, "；".join(bad))
    return "6 个绘制工具 + 橡皮擦都在选区内落了像素，选区外 0 变化"


# ---- 4 二级条：宽度 / 格数 -------------------------------------------------
@case(4, "二级条：七种工具的条宽与格数（形状370/箭头344/铅笔241/记号笔281/马赛克246/文字577/橡皮80）")
def case_04():
    rows, bad = [], []
    with Session(DRAW_SEL) as s:
        for tool in ("rect", "arrow", "pen", "marker", "mosaic", "text", "eraser"):
            s.click_bar(tool)
            (mx, mw, my, mh), edge = s.measure_sub_width(tool)
            expect = SUB_EXPECT_W[tool]
            cells = len(SUB_KINDS[tool])
            rows.append(f"{tool}:{mw}({cells}格)")
            if mw != expect:
                bad.append(f"{tool} 实测条宽 {mw} ≠ 代码预期 {expect}"
                           f"（{cells} 格；量到的左边界 x={mx}）")
            s.shot(f"case04-{tool}")
    need(not bad, "；".join(bad))
    return " ".join(rows)


# ---- 5 颜色 --------------------------------------------------------------
@case(5, "颜色：点色板取色 → 画一笔 → 笔画颜色 == 该色（并核对当前色大色块）")
def case_05():
    green = PALETTE[6]           # 0x22B14C
    g = ((green >> 16) & 0xFF, (green >> 8) & 0xFF, green & 0xFF)
    with Session(DRAW_SEL) as s:
        s.click_bar("pen")
        pal = sub_cell("pen", s.bar(), "Palette")
        cx, cy = palette_cell_center(pal, 6)
        s.click_px(cx, cy, settle=0.5)
        img = s.grab()
        sw = sub_cell("pen", s.bar(), "Swatch")
        n_sw = count_near(img, (sw[0] + 6, sw[1] + 10, sw[2] - 12, sw[3] - 20), g, 12)
        need(n_sw >= 100, f"点了色板第 7 格（绿 {g}）后当前色大色块没变色"
                          f"（{sw} 内只有 {n_sw} 个该色像素，期望 ≥100；"
                          f"点的是色板客户区 ({cx},{cy})）")
        s.drag_px(300, 400, 700, 400, settle=0.45)
        img = s.grab()
        s.shot("case05-color")
        n_line = count_near(img, (320, 380, 360, 40), g, 26)
        need(n_line >= 200, f"画出来的笔画不是色板选中的颜色："
                            f"(320,380,360,40) 内只有 {n_line} 个 {g} 像素（期望 ≥200）")
        red = count_near(img, (320, 380, 360, 40), DEFAULT_RED, 26)
        need(red < 40, f"笔画还是默认红 {DEFAULT_RED}（{red} 个像素）—— 选色没生效")
        return f"色板绿 {g}，笔画内 {n_line} 个像素吻合，默认红残留 {red}"


# ---- 6 线宽（owner bug 1） -------------------------------------------------
@case(6, "线宽：①选区内滚轮出胶囊且变粗 ②二级条上滚轮（owner 报卡住）③两笔厚度不同")
def case_06():
    notes = []
    # ① 选区内空白处滚轮
    with Session(DRAW_SEL) as s:
        s.click_bar("pen")
        tip = sub_cell("pen", s.bar(), "Tip")
        spot = (700, 350)                        # 选区内空白
        before = s.grab()                        # 先 park：放大镜正好压在胶囊位置上
        dot0 = count_pred(before, tip, lambda p: p[0] >= 250 and p[1] >= 250 and p[2] >= 250)
        s.move_px(*spot)
        s.wheel_px(spot[0], spot[1], 3, settle=0)   # 滚完立刻跑
        after = s.grab()                         # grab 内部先 park（260ms）+ 抓图，仍 < 900ms
        s.shot("case06a-wheel-in-selection")
        dot1 = count_pred(after, tip, lambda p: p[0] >= 250 and p[1] >= 250 and p[2] >= 250)
        capsule = (spot[0] + 6, spot[1] + 10, 260, 70)
        ncap, bcap = diff_stats(before, after, capsule)
        need(dot1 > dot0, f"在选区内滚了 3 格，笔尖预览没变粗（白点数 {dot0} → {dot1}，"
                          f"期望变大；滚轮点在客户区 {spot}）")
        need(ncap >= 500, f"滚轮后光标旁没有出现「线宽 N」胶囊（{capsule} 内只变了 {ncap} 像素，"
                          f"期望 ≥500 = 一张~100×28 的卡片；滚轮点在 {spot}）")
        notes.append(f"①笔尖白点 {dot0}→{dot1}，胶囊 {ncap}px")

        # ③ 两笔不同线宽 → 量厚度
        s.move_px(*spot)
        s.wheel_px(spot[0], spot[1], 4)
        s.drag_px(300, 430, 700, 430, settle=0.4)   # 加粗后的线宽
        s.shot("case06c-wide")
        img = s.grab()
        wide = thickness_at(img, 500, 400, 470, DEFAULT_RED, 60)
        notes.append(f"③加粗后厚度 {wide}px")

    with Session(DRAW_SEL) as s:
        s.click_bar("pen")
        s.drag_px(300, 430, 700, 430, settle=0.4)   # 默认线宽 3
        img = s.grab()
        s.shot("case06c-thin")
        thin = thickness_at(img, 500, 400, 470, DEFAULT_RED, 60)
        need(thin >= 2, f"默认线宽那一笔都量不到（厚度 {thin}px @ x=500）—— 先怀疑脚本坐标")
        need(wide > thin, f"加粗后笔画厚度没变大：窄 {thin}px / 粗 {wide}px（第二批滚轮 +4）")
        notes.append(f"③窄笔 {thin}px")

    # ② 二级条上滚轮 —— owner 说的"卡住"就是这一条
    with Session(DRAW_SEL) as s:
        s.click_bar("pen")
        tip = sub_cell("pen", s.bar(), "Tip")
        cx, cy = tip[0] + tip[2] // 2, tip[1] + tip[3] // 2
        before = s.grab()
        dot0 = count_pred(before, tip, lambda p: p[0] >= 250 and p[1] >= 250 and p[2] >= 250)
        s.move_px(cx, cy)
        s.wheel_px(cx, cy, 5, settle=0)           # 光标停在二级条的"笔尖格"上滚
        after = s.grab()
        s.shot("case06b-wheel-on-subbar")
        dot1 = count_pred(after, tip, lambda p: p[0] >= 250 and p[1] >= 250 and p[2] >= 250)
        ncap, _ = diff_stats(before, after, (cx + 6, cy + 10, 260, 70))
        need(dot1 > dot0,
             f"在二级条（笔尖格 {tip}）上滚 5 格，线宽没有任何变化"
             f"（笔尖预览白点数 {dot0} → {dot1}，胶囊变化 {ncap} 像素）"
             f" —— owner 报的「卡住」：光标停在二级条上时滚轮被整段吞掉"
             f"（0.6.9 的 wheel_at 是 `Some(_) => return false`）")
        notes.append(f"②二级条上滚轮 笔尖 {dot0}→{dot1}")
    return "；".join(notes)


# ---- 7 文字输入框（owner bug 2） -------------------------------------------
@case(7, "文字输入：点 T → 框内看到底图（无色块）→ 真键盘打字浮在底图上 → 回车落到画布")
def case_07():
    """**判据换过一次**（AM-0007 三轮，owner 改口：「文本输入不需要背景色块」）。

    老判据是"框内底色或 1px 边框要和周围白底有区别"（数 outer 里的非白像素 ≥60）。
    0.6.10 去掉底色块 + 边框之后，这条**变成假绿**：它数到的 9412 个非白像素
    全部来自"输入框伸出选区右侧、压在未选区压暗层上"的那一条（输入框 576px 宽，
    点 (1700,500) 时右边界落到 2274，而选区只到 2100）—— 框自己贡献 0 个像素。

    新口径按 owner 的原话拆成三件事，一条都不能靠"框可见"来蒙：
      ① 框内 = **底图原像素**（白底上就是纯白 ≥90%）→ 证明没有不透明色块；
      ② 真键盘打字后**框内出现墨色字形** → 这才是"看得见"（透明框的前提）；
      ③ 回车后文字落到画布、输入框销毁。
    为此点击点挪到选区左侧 (1500,500)：576×40 的框整个落在选区内，
    量到的像素不再混进压暗层。（"无 1px 边框 / 工字指针"由用例 18 用蓝块钉。）
    """
    problems = []
    with Session(TEXT_SEL) as s:
        s.click_bar("text")
        # 先把背景确认为纯白（否则"白底白框"复现不出来，断言就没意义）
        img = s.grab()
        need(count_near(img, (1500, 400, 400, 300), (255, 255, 255), 6) > 100000,
             "测试背景不是纯白（自绘背景窗没生效）—— 这条用例的前提不成立")
        cx, cy = 1500, 500                 # 框 = 1498..2074，稳稳落在选区 1400..2100 里
        s.click_px(cx, cy, settle=0.7)
        ed, eh, kind = s.editor_rect()
        need(ed is not None,
             f"点 T 再点选区（客户区 {(cx, cy)}）后没有找到 Edit 窗口 —— 输入框根本没建")
        img = s.grab(park=False)          # 不动鼠标：输入框是子/顶层窗口，跟鼠标无关
        s.shot("am0610-case07-editor")
        ex, ey, ew, eh2 = ed
        print(f"      输入框 Edit hwnd={eh} 类型={kind} 客户区矩形 {(ex, ey, ew, eh2)}")
        need(ex >= TEXT_SEL[0] and ex + ew <= TEXT_SEL[0] + TEXT_SEL[2],
             f"脚本几何失配：输入框 {(ex, ey, ew, eh2)} 伸出了选区 {TEXT_SEL}，"
             f"框内会混进压暗层（老判据就是这么假绿的）—— 先修脚本")
        # ① 框内是底图原像素（纯白），不是主题底 #F2F2F2（老版会满框）
        inner = (ex + 5, ey + 5, ew - 10, eh2 - 10)
        total = inner[2] * inner[3]
        n_white = count_pred(img, inner, lambda p: p[0] >= 250 and p[1] >= 250 and p[2] >= 250)
        n_bg = count_near(img, inner, PANEL_BG_LIGHT, 6)
        if n_white / total < 0.90:
            problems.append(
                f"框内没有显示底图（白底纯白只剩 {n_white / total:.0%}，期望 ≥90%）："
                f"框 {(ex, ey, ew, eh2)} 内有 {n_bg} 个 #F2F2F2"
                f"（{n_bg / total:.0%}）—— 又变成一块不透明底色了")
        # ② 真键盘打字 → 字形必须浮在这块底图上
        type_ascii("ABC")
        type_unicode(eh, "测试")
        sleep(250)
        txt = edit_text(eh)
        if not txt.strip():
            problems.append("按键没有进到输入框（Edit 里是空的）")
        img_typed = s.grab()
        s.shot("am0610-case07-typed")
        n_ink = count_pred(img_typed, inner,
                           lambda p: p[0] > 120 and p[1] < 120 and p[2] < 120)  # 默认红字
        if n_ink < 30:
            problems.append(f"打字后框内看不到字形：只有 {n_ink} 个墨色像素（期望 ≥30）"
                            f" —— 框透明的「前提」是字看得见，否则用户等于在盲打")
        # ③ 回车 → 文字落到画布上
        key_tap(VK["enter"], settle=0.8)
        img2 = s.grab()
        s.shot("am0610-case07-committed")
        box = (cx - 20, cy - 40, 420, 110)
        ink = count_pred(img2, box,
                         lambda p: p[0] > 120 and p[1] < 120 and p[2] < 120)  # 默认红字
        if ink < 40:
            problems.append(f"回车后文字没画到画布上（{box} 内红字像素 {ink}，期望 ≥40；"
                            f"输入的是 {txt!r}）")
        if edit_windows(s.hwnd):
            problems.append("回车后输入框窗口没销毁（会留在屏幕上能继续打字）")
        need(not problems, "；".join(problems))
        return (f"框 @{(ex, ey, ew, eh2)} 内纯白 {n_white / total:.0%}（#F2F2F2 仅 {n_bg / total:.1%}）；"
                f"输入 {txt!r} 时框内墨字 {n_ink}px → 回车后画布红字 {ink}px")


# ---- 8 撤销 / 重做 -------------------------------------------------------
@case(8, "撤销/重做：画 3 笔 → Ctrl+Z×3 回到原样 → Ctrl+Y×3 完全复原")
def case_08():
    with Session(DRAW_SEL) as s:
        s.click_bar("pen")
        ref = s.grab()
        s.shot("case08-ref")
        for y in (420, 500, 580):
            s.drag_px(300, y, 700, y, settle=0.35)
        three = s.grab()
        s.shot("case08-three")
        n3, _ = diff_stats(ref, three, (280, 380, 460, 240))
        need(n3 >= 300, f"3 笔只画出 {n3} 个像素（期望 ≥300）—— 前置条件不成立")
        for _ in range(3):
            key_combo(VK["ctrl"], VK["z"], settle=0.3)
        undone = s.grab()
        s.shot("case08-undone")
        nu, bbu = diff_stats(ref, undone, (280, 380, 460, 240))
        need(nu <= 5, f"Ctrl+Z×3 后画面没回到原样：还有 {nu} 个像素不同（bb={bbu}）")
        for _ in range(3):
            key_combo(VK["ctrl"], VK["y"], settle=0.3)
        redone = s.grab()
        s.shot("case08-redone")
        nr, bbr = diff_stats(three, redone, (280, 380, 460, 240))
        need(nr <= 5, f"Ctrl+Y×3 后没恢复成 3 笔的样子：{nr} 个像素不同（bb={bbr}）")
        return f"3 笔 {n3}px → 撤销后差 {nu}px → 重做后差 {nr}px"


# ---- 9 复制 --------------------------------------------------------------
@case(9, "复制：点复制格 → 剪贴板里有图且尺寸 == 选区尺寸")
def case_09():
    seq0 = clip_seq()
    with Session(DRAW_SEL) as s:
        sx, sy, sw, sh = s.sel
        cx, cy = bar_cell_center(s.bar(), BAR_KINDS.index("copy"))
        s.click_px(cx - 6, cy, settle=0.6)       # 左段 26px = 直接复制（右段是展开菜单）
        need(wait_no_overlay(6), "点了复制格，覆盖层没关（交付链路没走通）")
    sleep(500)
    need(clip_seq() != seq0, f"复制后剪贴板序号没变（{seq0}）—— 什么都没写进去")
    size = clip_dib_size()
    need(size is not None, "复制后剪贴板里没有 CF_DIB 图像")
    need(abs(size[0] - sw) <= 2 and abs(size[1] - sh) <= 2,
         f"剪贴板图尺寸 {size} ≠ 选区 {(sw, sh)}")
    return f"剪贴板 {size} == 选区 {(sw, sh)}（序号 {seq0}→{clip_seq()}）"


# ---- 10 保存到截图库 ------------------------------------------------------
@case(10, "保存到截图库：点保存格 → screenshots 目录新增一张同尺寸 PNG")
def case_10():
    before = set(os.listdir(SHOT_DIR)) if os.path.isdir(SHOT_DIR) else set()
    with Session(DRAW_SEL) as s:
        sx, sy, sw, sh = s.sel
        cx, cy = bar_cell_center(s.bar(), BAR_KINDS.index("save"))
        s.click_px(cx, cy, settle=0.6)
        need(wait_no_overlay(8), "点了保存格，覆盖层没关（交付链路没走通）")
    t0 = time.time()
    new = []
    while time.time() - t0 < 6:
        now = set(os.listdir(SHOT_DIR)) if os.path.isdir(SHOT_DIR) else set()
        new = sorted(now - before)
        if new:
            break
        sleep(250)
    need(new, f"{SHOT_DIR} 里没有新增文件（点了保存格，等 6s）")
    path = os.path.join(SHOT_DIR, new[-1])
    need(os.path.getsize(path) > 1000, f"新文件 {path} 只有 {os.path.getsize(path)} 字节")
    im = Image.open(path)
    need(abs(im.size[0] - sw) <= 2 and abs(im.size[1] - sh) <= 2,
         f"存下来的图尺寸 {im.size} ≠ 选区 {(sw, sh)}")
    im.close()
    return f"新增 {new[-1]}，尺寸 {im.size} == 选区 {(sw, sh)}"


# ---- 11 贴图（pin） -------------------------------------------------------
@case(11, "贴图：点图钉格 → 出现置顶「看图」窗，尺寸 == 选区")
def case_11():
    close_peeks()                     # 贴图窗会被复用，场上留一张就没法判"这次贴出来的"
    vis0 = {(t, r) for h, c, t, r, vis, top in enum_windows()
            if vis and t == PEEK_TITLE}
    created = 0
    try:
        with Session((1400, 300, 500, 360)) as s:
            sx, sy, sw, sh = s.sel
            cx, cy = bar_cell_center(s.bar(), BAR_KINDS.index("pin"))
            s.click_px(cx, cy, settle=0.6)
            need(wait_no_overlay(8), "点了贴图格，覆盖层没关")
            t0 = time.time()
            hit = None
            while time.time() - t0 < 6:
                for h, c, t, r, vis, top in enum_windows():
                    if vis and t == PEEK_TITLE and (t, r) not in vis0:
                        hit = (h, r, top)
                        break
                if hit:
                    break
                sleep(200)
            need(hit, f"点了贴图格，6s 内没有出现标题为「{PEEK_TITLE}」的可见窗口")
            h, r, top = hit
            created = h
            need(abs(r[2] - sw) <= 40 and abs(r[3] - sh) <= 40,
                 f"贴图窗尺寸 {(r[2], r[3])} 与选区 {(sw, sh)} 差太多")
            need(top, f"贴图窗不在置顶层（{r}）—— 用户切窗口就被盖住了")
            return f"「{PEEK_TITLE}」窗 {r} 置顶，选区 {(sw, sh)}"
    finally:
        if created:
            user32.PostMessageW(created, WM_CLOSE, 0, 0)
            sleep(600)


# ---- 12 取消 -------------------------------------------------------------
@case(12, "取消：点 ✕ → 覆盖层消失，且不产生新文件、不动剪贴板")
def case_12():
    before = set(os.listdir(SHOT_DIR)) if os.path.isdir(SHOT_DIR) else set()
    seq0 = clip_seq()
    with Session(DRAW_SEL) as s:
        s.click_bar("pen")
        s.drag_px(300, 450, 600, 450, settle=0.35)      # 画一笔再取消
        cx, cy = bar_cell_center(s.bar(), BAR_KINDS.index("cancel"))
        s.click_px(cx, cy, settle=0.6)
        need(wait_no_overlay(6), "点了 ✕，覆盖层没关")
    sleep(900)
    after = set(os.listdir(SHOT_DIR)) if os.path.isdir(SHOT_DIR) else set()
    new = sorted(after - before)
    need(not new, f"取消却往 {SHOT_DIR} 写了文件：{new}")
    need(clip_seq() == seq0, f"取消却动了剪贴板（序号 {seq0} → {clip_seq()}）")
    return "覆盖层关了，0 个新文件，剪贴板序号没动"


# ---- 13 下拉菜单 ---------------------------------------------------------
@case(13, "下拉：字号下拉能开/能关、选中更大档 → 画出的字更高")
def case_13():
    with Session(TEXT_SEL) as s:
        s.click_bar("text")
        # 先量默认字号下的输入框高度
        s.click_px(1700, 700, settle=0.6)
        ed, eh, _ = s.editor_rect()
        need(ed is not None, "点 T 后没出现输入框，字号这条没法验")
        h0 = ed[3]
        # 空文本回车 = 关掉输入框且不提交（不能用 Esc：0.6.9 上 Esc 会连整次截图一起取消，
        # 那是 case 16 专门盯的另一条缺陷，这里不能踩到它）
        key_tap(VK["enter"], settle=0.6)
        need(not s.editor_rect()[0], "回车没关掉文字输入框（空文本应该只是丢弃）")
        before = s.grab()
        fs = sub_cell("text", s.bar(), "FontSize")
        s.click_px(fs[0] + fs[2] // 2, fs[1] + fs[3] // 2, settle=0.55)
        opened = s.grab()
        s.shot("case13-drop-open")
        zone = (0, s.bar()[1] + BAR_H + SUB_DY + SUB_H, SCREEN_W, 340)
        n_open, bb = diff_stats(before, opened, zone)
        need(n_open > 3000 and bb is not None,
             f"点字号框后没弹出下拉（{zone} 内只变了 {n_open} 像素）")
        need(abs(bb[2] - 208) <= 24, f"下拉宽度 {bb[2]}px，期望 ≈208（几何不符：{bb}）")
        need(abs(bb[3] - (12 + 8 * 28)) <= 30,
             f"下拉高度 {bb[3]}px，期望 ≈{12 + 8 * 28}（8 档字号；{bb}）")
        # 选最后一档（32 号）
        row = 7
        iy = bb[1] + 6 + row * 28 + 14
        ix = bb[0] + bb[2] // 2
        s.click_px(ix, iy, settle=0.55)
        closed = s.grab()
        s.shot("case13-drop-picked")
        n_closed, _ = diff_stats(before, closed, zone)
        need(n_closed < 400, f"选完字号下拉没收起（{zone} 内还差 {n_closed} 像素）")
        # 再点开输入框，量高度
        s.click_px(1700, 700, settle=0.7)
        ed, eh, _ = s.editor_rect()
        need(ed is not None, "选完字号后点画布没出现输入框")
        h1 = ed[3]
        s.shot("case13-editor-big")
        need(h1 > h0 + 60,
             f"选了更大字号（32 档）后输入框高度没变：{h0}px → {h1}px"
             f"（期望 {text_px(0) + 10} → {text_px(7) + 10} 左右）")
        key_tap(VK["enter"], settle=0.6)
        return f"下拉 {bb[2]}×{bb[3]} 开/收正常；输入框高度 {h0}→{h1}"


# ---- 14 橡皮擦 ----------------------------------------------------------
@case(14, "橡皮擦：画一笔 → 沿笔迹擦 → 像素回到画布原色（不是被擦成别的颜色）")
def case_14():
    with Session(DRAW_SEL) as s:
        s.click_bar("pen")
        ref = s.grab()
        s.drag_px(300, 500, 800, 500, settle=0.4)
        pen = s.grab()
        band = (290, 480, 520, 42)
        n_ink, _ = diff_stats(ref, pen, band)
        need(n_ink >= 300, f"先画的这一笔就不够（{band} 内 {n_ink} 像素，期望 ≥300）")
        s.click_bar("eraser")
        s.poly_px([(300, 500), (450, 500), (600, 500), (750, 500), (800, 500)])
        erased = s.grab()
        s.shot("case14-erased")
        n_diff, bb = diff_stats(ref, erased, band)
        need(n_diff <= 40, f"橡皮擦过之后没回到画布原色：与原画布还差 {n_diff} 个像素"
                           f"（bb={bb}；期望 ≤40 —— 大了说明擦出来的是某个新颜色）")
        return f"笔画 {n_ink}px → 擦后与原画布只差 {n_diff}px"


# ---- 15 指针 ------------------------------------------------------------
@case(15, "指针：未选区 / 文字工具 / 铅笔工具 三者光标句柄互不相同")
def case_15():
    handles = {}
    with Session(DRAW_SEL) as s:
        # ① 没选区：Esc 掉再重新进一次太麻烦 —— 用"选区外"更贴合实际用法
        move(1500 + s.ox, 1100 + s.oy)
        sleep(300)
        handles["空白区"] = cursor_handle()
        s.click_bar("text")
        move(600 + s.ox, 500 + s.oy)
        sleep(300)
        handles["文字工具"] = cursor_handle()
        s.click_bar("pen")
        move(600 + s.ox, 500 + s.oy)
        sleep(300)
        handles["铅笔工具"] = cursor_handle()
        s.shot("case15-cursors")
    need(all(handles.values()), f"有位置取不到光标句柄：{handles}")
    if len(set(handles.values())) != 3:
        raise CaseFail(f"三种状态的指针句柄没有全部互不相同：{handles} —— "
                       f"说明有一处没换指针（用户看不出'这里能画'）")
    return " / ".join(f"{k}=0x{v:X}" for k, v in handles.items())


# ---- 16 文字输入框里的 Esc（本轮新发现） ---------------------------------
@case(16, "文字输入时按 Esc：第一记只收输入框（会话存活），第二记才退出会话")
def case_16():
    """Esc 的层级：**输入框 → 「更多」面板 → 下拉 → 二级面板 → 菜单 → 退出会话**。

    0.6.10 实测的真机 bug：第一记 Esc 之后输入框确实被销毁了（`esc_closes_editor`
    生效），但**紧接着又来了一记 Esc**，那时 `editor == 0`，落进 `WM_KEYDOWN 0x1B`
    的 else → `done = cancel()`：用户只是想收输入框，结果标注和选区一起丢掉。
    时序探针量到：框消失 ~20ms 后覆盖层就没了（与按住时长无关，10ms/90ms 都复现）。

    所以这条用例不能只"Esc 一下 → 看覆盖层在不在"（那一帧可能正好还没炸），
    必须**分段采样**：
      ① 第一记 Esc 之后**持续 1.5s** 盯覆盖层，任何时刻消失都算失败（这才能抓到
         "框收对了、然后 20ms 后被取消"这种延迟炸弹）；
      ② 期间还要确认"标注没丢"（先画一笔铅笔，Esc 之后那笔必须还在）——
         覆盖层还在但 ops 被清空，对用户是一样的损失；
      ③ 第二记 Esc 必须**真的退出会话**（守卫不许把层级压平，否则用户得多按几次）。
    """
    with Session(TEXT_SEL) as s:
        # ⓪ 先留一笔标注当"人质"：取消会话会连它一起丢
        s.click_bar("pen")
        s.drag_px(1450, 350, 1700, 400, settle=0.4)
        hostage = (1440, 340, 280, 80)
        ink0 = count_pred(s.grab(), hostage,
                          lambda p: p[0] > 120 and p[1] < 120 and p[2] < 120)
        need(ink0 >= 100, f"前置条件不成立：铅笔那一笔只有 {ink0} 个墨色像素（期望 ≥100）")

        s.click_bar("text")
        s.click_px(1500, 500, settle=0.8)      # 框 1498..2074，落在选区内
        ed, eh, _ = s.editor_rect()
        need(ed is not None, "点 T 后没出现输入框，前置条件不成立")
        type_ascii("AB")                       # 先打两个字，模拟"正在写标注"
        type_unicode(eh, "中文")               # 中文走 WM_CHAR（真 IME 见报告里的手测清单）
        sleep(200)

        # ① 第一记 Esc：只该收输入框；之后 1.5s 内覆盖层一次都不许消失
        t0 = time.time()
        key_tap(VK["esc"], settle=0)
        ed_gone_ms = dead_ms = None
        while (time.time() - t0) * 1000 < 1500:
            sleep(0.010)                       # 10ms 一格：框消失与覆盖层消失要能分开报
            now_ms = (time.time() - t0) * 1000
            if ed_gone_ms is None and not s.editor_rect()[0]:
                ed_gone_ms = now_ms
            if not find_overlay():
                dead_ms = now_ms
                break
        s.shot("am0610-case16-esc1")
        if dead_ms is not None:
            gap = "" if ed_gone_ms is None else (
                f"，相隔 {dead_ms - ed_gone_ms:.0f}ms"
                if dead_ms - ed_gone_ms >= 10 else "，几乎同一格（<10ms）")
            need(False,
                 f"输入框开着时按 Esc：框在 {ed_gone_ms or 0:.0f}ms 确实收了，"
                 f"但覆盖层在 {dead_ms:.0f}ms 也没了{gap} —— **整次截图被取消了**，"
                 f"用户只是想收输入框，结果标注和选区一起丢。"
                 f"期望：Esc 只 DestroyWindow(editor)，会话继续；第二记 Esc 才退出")
        need(ed_gone_ms is not None,
             f"第一记 Esc 之后 1.5s 输入框还在（框 {ed}）—— Esc 没被输入框消费")
        # ② 标注人质还在（覆盖层活着但 ops 被清 = 一样丢东西）
        ink1 = count_pred(s.grab(), hostage,
                          lambda p: p[0] > 120 and p[1] < 120 and p[2] < 120)
        need(ink1 >= ink0 * 0.9,
             f"第一记 Esc 之后画布上的标注少了：铅笔那笔 {ink0} → {ink1} 个墨色像素"
             f"（期望不减少）—— 会话状态被清了")
        # ②b Esc = **丢弃**这次输入：打的"AB中文"不许落到画布上
        ink_txt = count_pred(s.grab(), (1460, 470, 620, 90),
                             lambda p: p[0] > 120 and p[1] < 120 and p[2] < 120)
        need(ink_txt < 40,
             f"Esc 之后打的字却落到画布上了（框内区域有 {ink_txt} 个墨色像素，期望 <40）"
             f" —— Esc 的语义是丢弃，不是提交")
        # ③ 第二记 Esc：这次必须真的退出会话（层级不许被压平）
        key_tap(VK["esc"], settle=0.7)
        need(not find_overlay(),
             "输入框已经关了，第二记 Esc 却没退出会话 —— 守卫把 Esc 层级压平了"
             "（用户得按第三次才出得去）")
        return (f"第一记 Esc：框 {ed_gone_ms:.0f}ms 内消失、之后 1.5s 会话存活、"
                f"标注未丢（{ink0}→{ink1}px）；第二记 Esc 正常退出")


# ---- 更多面板几何（照抄 snip_native.rs: PANEL_W / PANEL_ITEM_H / PANEL_PAD / 8 行）
PANEL_W_MORE, PANEL_ITEM_H, PANEL_PAD_MORE, PANEL_N = 176, 30, 6, 8

# 面板里的行序 == MORE_TOOLS（用户拍板的顺序，一个不差）
MORE_ROW = {"line": 0, "number": 1, "callout": 2, "block": 3,
            "sticker": 4, "check": 5, "cross": 6, "image": 7}


def more_panel_rect(s):
    """面板矩形：右缘对齐「更多」格右缘（夹屏）；下方放不下翻到主条上方。

    这里只实现**没有二级条压在下面**的那个分支（`subbar[2] > 0 &&
    subbar[0] + subbar[2] > x` 时锚点下沉到二级条下沿）。用例 17/18/19
    都是"当前工具没有二级条"的时机点的「更多」，所以够用；要在别的时机
    点它，先补上那个分支，否则点空会表现成"面板没弹出来"。
    """
    bar = s.bar()
    cell = bar_cell_rect(bar, BAR_KINDS.index("more"))
    right = cell[0] + cell[2]
    x = max(4, min(SCREEN_W - PANEL_W_MORE - 4, right - PANEL_W_MORE))
    y = bar[1] + bar[3] + 4
    h = PANEL_PAD_MORE * 2 + PANEL_N * PANEL_ITEM_H
    if y + h > SCREEN_H - 4:
        y = max(4, bar[1] - 4 - h)
    return (x, y, PANEL_W_MORE, h)


def more_row_center(s, idx):
    """第 idx 行的中心（客户区坐标）"""
    p = more_panel_rect(s)
    return (p[0] + p[2] // 2, p[1] + PANEL_PAD_MORE + idx * PANEL_ITEM_H + PANEL_ITEM_H // 2)


# ---- 17 更多面板（AM-0007 新增） -------------------------------------------
@case(17, "更多面板：点「更多」格弹出 8 工具面板 → 选直线能画线 → 开/收正常")
def case_17():
    """几何照抄 snip_native.rs：PANEL_W=176 / PANEL_ITEM_H=30 / PANEL_PAD=6 / 8 行。
    面板锚点：无二级条时 = 主条底 + 4；右缘对齐「更多」格右缘（夹屏）。"""
    with Session(DRAW_SEL) as s:
        pre = s.grab()
        s.click_bar("more")
        p = more_panel_rect(s)
        zone = (p[0] - 4, p[1] - 4, p[2] + 8, p[3] + 8)
        opened = s.grab()
        s.shot("case17-panel-open")
        n_open, _ = diff_stats(pre, opened, zone)
        need(n_open > 2500,
             f"点「更多」格后没有弹出工具面板（{zone} 内只变了 {n_open} 像素，"
             f"期望 ≥2500 = 一张 {p[2]}×{p[3]} 的卡片；点的是主条最后一格）")
        # 第 1 行（直线）：行中心 = 面板顶 + PAD + 0×IH + IH/2
        s.click_px(*more_row_center(s, MORE_ROW["line"]), settle=0.5)
        closed = s.grab()
        s.shot("case17-panel-picked")
        n_closed, _ = diff_stats(pre, closed, zone)
        need(n_closed < 300, f"选完直线后面板没收起（面板区还差 {n_closed} 像素）")
        # 直线工具真的能画
        before = s.grab()
        s.drag_px(320, 380, 700, 470)
        after = s.grab()
        s.shot("case17-line-drawn")
        n_line, _ = diff_stats(before, after, (300, 360, 420, 130))
        need(n_line >= 40,
             f"面板选了直线工具后拖拽没画出线（(300,360,420,130) 内只变 {n_line} 像素，期望 ≥40）")
        # 再开一次 → 点面板外（选区内空白）收起
        s.click_bar("more")
        mid = s.grab()
        n2, _ = diff_stats(pre, mid, zone)
        need(n2 > 2500, "第二次点「更多」格面板没再弹出来")
        s.click_px(350, 850, settle=0.5)
        gone = s.grab()
        n3, _ = diff_stats(pre, gone, zone)
        need(n3 < 300, f"点面板外没把面板关掉（面板区还差 {n3} 像素）")
        return f"面板 {p[2]}×{p[3]} 开/收正常；直线落像素 {n_line}"


# ---- 18 文字输入框：无底色块 / 无边框 / 工字指针（AM-0007 三轮验收） --------
@case(18, "文字输入框：框内看到底图原像素（无色块、无 1px 边框），输入期间指针恒为工字")
def case_18():
    """为什么不能直接在白底上量"框内还是不是白的"：

    白底 255 与主题底 #F2F2F2 只差 13/255 —— 阈值放宽到能容下它，就等于什么都
    没测（老版会假绿）。所以先把底色变成一块**已知实心色**：色板第 9 格深蓝 →
    「更多」→「色块遮挡」画一块不透明蓝矩形 → 文字框开在它上面。判据：

      · 修好后：键色被 `LWA_COLORKEY` 抠掉 → 框内非字形像素 = 蓝块的像素（≥90%）
      · 老版（不透明主题底刷满）：框内几乎全是 #F2F2F2，对蓝色匹配率 ≈ 0%
      · 1px 边框：老版 `WS_BORDER` 会在框矩形最外一圈留一条可见线（≈0% 匹配）

    桌面背景长什么样都干扰不到这套判据 —— 比的是"框内像素 vs 我自己画的实心色"。
    """
    BLUE, GREEN = PALETTE[8], PALETTE[6]           # 0x3F48CC / 0x22B14C
    blue = ((BLUE >> 16) & 0xFF, (BLUE >> 8) & 0xFF, BLUE & 0xFF)
    green = ((GREEN >> 16) & 0xFF, (GREEN >> 8) & 0xFF, GREEN & 0xFF)
    with Session(TEXT_SEL) as s:
        # ① 已知实心色底（蓝）：色板取色 → 「更多」→ 色块遮挡 → 拖一块
        #    几何讲究：`text_edit_rect` 的夹屏用的是**画布**宽高（2560×1600），不是选区宽，
        #    默认字号下框宽 576px —— 点在选区中间时框会一路戳到选区外。所以这里把点击点
        #    放到选区左侧，让 576×40 的框整个落在蓝块里（框 = 点击点 −2px 起，见 start_text）。
        s.click_bar("pen")
        pal = sub_cell("pen", s.bar(), "Palette")
        s.click_px(*palette_cell_center(pal, 8), settle=0.45)
        pre_block = s.grab()
        s.click_bar("more")
        s.click_px(*more_row_center(s, MORE_ROW["block"]), settle=0.55)
        # 1450..2098 / 400..620：盖住后面算出来的输入框矩形（1518..2094 / 458..498）
        s.drag_px(1450, 400, 2098, 620, settle=0.45)
        blk = s.grab()
        s.shot("am0610-case18-block")
        n_blk, _ = diff_stats(pre_block, blk, (1440, 390, 680, 240))
        need(n_blk >= 20000,
             f"前置条件不成立：色块遮挡没画出实心块（(1440,390,680,240) 内只变了 {n_blk} 像素，"
             f"期望 ≥20000；我画的是客户区 (1450,400)→(2098,620)）")
        n_blue_ref = count_near(blk, (1560, 430, 400, 140), blue, 16)
        need(n_blue_ref >= 40000,
             f"色块颜色不是色板第 9 格 {blue}：(1560,430,400,140) 内只有 {n_blue_ref} 个该色像素"
             f"（期望 ≥40000）—— 先怀疑色板点歪了或色块工具没被选中")

        # ② 文字工具 + 绿墨（蓝底上才看得见字形）→ 点蓝块开框
        s.click_bar("text")
        tpal = sub_cell("text", s.bar(), "Palette")
        s.click_px(*palette_cell_center(tpal, 6), settle=0.45)
        s.click_px(1520, 460, settle=0.8)
        ed, eh, kind = s.editor_rect()
        need(ed is not None,
             "点文字工具后点蓝块（客户区 (1520,460)）没有出现 Edit 窗口 —— 输入框根本没建")
        frame = s.grab()                        # park 后抓：光标不进 BitBlt，胶囊也挪开了
        s.shot("am0610-case18-editor")
        ex, ey, ew, eh2 = ed
        print(f"      Edit hwnd={eh} 类型={kind} 客户区 {(ex, ey, ew, eh2)}"
              f"（蓝块 1450..2098 / 400..620）")
        need(ex >= 1450 and ey >= 400 and ex + ew <= 2098 and ey + eh2 <= 620,
             f"脚本几何失配：输入框 {(ex, ey, ew, eh2)} 没落在蓝块 (1450,400)-(2098,620) 里，"
             f"下面量『框内是否等于蓝』就没意义了 —— 先修脚本，不是产品问题")

        # ③ 框内：非字形像素必须等于底图实心色
        inner = (ex + 5, ey + 5, ew - 10, eh2 - 10)
        total = inner[2] * inner[3]
        n_blue = count_near(frame, inner, blue, 20)
        n_bg = count_near(frame, inner, PANEL_BG_LIGHT, 6)
        rate = n_blue / total
        need(rate >= 0.90,
             f"输入框里看不到底图原像素：框矩形 {(ex, ey, ew, eh2)} 内只有 {rate:.0%} 的像素"
             f"等于底图实心色 {blue}（{n_blue}/{total}，期望 ≥90%）—— 老版会用不透明主题底刷满，"
             f"这里量到 {n_bg} 个 #F2F2F2（{n_bg / total:.0%}）")
        need(n_bg / total < 0.05,
             f"输入框内有一整块主题底色：{n_bg / total:.0%} 的像素是 #F2F2F2（期望 <5%）"
             f" —— 色键没挂上（走到了 edit_fill 的兜底路径，框会变成一块不透明色块）")

        # ④ 最外 1px 一圈不该有边框（老版 WS_BORDER）
        ring = [(x, ey) for x in range(ex, ex + ew)]
        ring += [(x, ey + eh2 - 1) for x in range(ex, ex + ew)]
        ring += [(ex, y) for y in range(ey + 1, ey + eh2 - 1)]
        ring += [(ex + ew - 1, y) for y in range(ey + 1, ey + eh2 - 1)]
        near = sum(1 for (x, y) in ring
                   if max(abs(frame.getpixel((x, y))[i] - blue[i]) for i in range(3)) <= 20)
        rr = near / len(ring)
        need(rr >= 0.70,
             f"输入框边缘有可见的框线：最外 1px 一圈只有 {rr:.0%} 的像素是底图色"
             f"（{near}/{len(ring)}，期望 ≥70%）—— 老版 `WS_BORDER` 就是这条 1px 线")

        # ⑤ 指针：输入框开着期间恒为 IDC_IBEAM，不能是 IDC_CROSS
        ib, cr = sys_cursor(IDC_IBEAM), sys_cursor(IDC_CROSS)
        need(ib and cr, "取不到系统 IBEAM/CROSS 句柄（脚本问题，不是产品 bug）")
        s.move_px(1700, 760, settle=0.4)        # 选区内、输入框外
        h_out = cursor_handle()
        s.move_px(1780, ey + eh2 // 2, settle=0.4)   # 正压在输入框上
        h_in = cursor_handle()
        s.shot("am0610-case18-cursor")
        need(h_out == ib,
             f"输入框开着、指针停在选区内 (1700,760) 时不是工字：{h_out:#x}"
             f"（期望 IDC_IBEAM {ib:#x}）")
        need(h_out != cr, f"指针还是十字 {cr:#x} —— 输入框开着时不该出现十字")
        need(h_in == ib,
             f"指针正压在输入框上 {h_in:#x} 时不是工字（期望 {ib:#x}；EDIT 的类光标也是工字）")

        # ⑥ 字形确实浮在这块底图上（只抠键色，不抠墨色）
        type_unicode(eh, "AB")
        sleep(250)
        typed = s.grab()
        s.shot("am0610-case18-glyph")
        n_glyph = count_near(typed, inner, green, 60)
        need(n_glyph >= 20,
             f"输入框里没有字形：框内只有 {n_glyph} 个绿字像素（期望 ≥20）"
             f" —— 键色把墨色也抠掉了，或者 EDIT 没在画")
        need(count_near(typed, inner, blue, 20) / total >= 0.85,
             "打了字之后框内的底图像素被冲掉了（期望非字形像素仍然基本全是底图色）")

        # ⑦ EDIT 还在窗口树里（class=Edit）；顺带把 LAYERED 记进证据
        eds = edit_windows(s.hwnd)
        need(eds, "窗口树里找不到 class=Edit 的输入框（EDIT 控件不见了）")
        exs = user32.GetWindowLongW(eh, -20)
        layered = bool(exs & 0x00080000)
        key_tap(VK["enter"], settle=0.7)
        need(not s.editor_rect()[0], "回车后输入框没销毁")

        return (f"框内底图色匹配 {rate:.0%}（#F2F2F2 仅 {n_bg / total:.1%}，老版会满框）；"
                f"1px 外圈匹配 {rr:.0%}（无边框）；指针 {h_out:#x}/{h_in:#x} == IBEAM {ib:#x}；"
                f"字形 {n_glyph}px；WS_EX_LAYERED={layered}；Edit 在窗口树里（{kind}）")


# ---- 19 勾/叉图章：语义色固定（AM-0007 三轮验收） -------------------------
def ring4(img, cx, cy, r=13):
    """圆心 (cx,cy) 半径 r 的四个正方向的像素。

    为什么是 r=13 而不是中心：图章 = 半径 15 的实心圆 + 中央的白勾/白叉
    （笔画只到 ±6.6 / ±5.2），所以"半径 13 的四个方向"必定落在**纯色圆底**上，
    既避开中央白色笔画，又离 AA 边缘（15）还有 2px。
    """
    return [img.getpixel((cx + dx, cy + dy))[:3]
            for dx, dy in ((r, 0), (-r, 0), (0, r), (0, -r))]


@case(19, "勾选图章：圆底固定绿 0x1F8A4C（不跟标注色）；叉号图章固定红 0xD32F2F")
def case_19():
    """判据来源：`stamp_color()` —— 勾/叉是**语义色**，不随当前标注色走。

    所以这里故意**不点色板**，让当前标注色保持默认红：如果实现退回
    "圆底 = 标注色"（0.6.9 的行为），量到的就是红而不是绿，这条必挂。
    """
    CHECK, CROSS = (0x1F, 0x8A, 0x4C), (0xD3, 0x2F, 0x2F)

    def mean_rgb(px):
        return tuple(round(sum(p[i] for p in px) / len(px)) for i in range(3))

    with Session(TEXT_SEL) as s:                     # 纯白底：图章颜色最好量
        s.click_bar("more")
        s.click_px(*more_row_center(s, MORE_ROW["check"]), settle=0.55)
        spot = (1700, 480)
        s.click_px(*spot, settle=0.6)
        img = s.grab()
        s.shot("am0610-case19-check")
        px = ring4(img, *spot)
        off = [p for p in px if max(abs(p[i] - CHECK[i]) for i in range(3)) > 26]
        need(not off,
             f"勾选图章的圆底不是固定绿 {CHECK}：在圆心 {spot} 半径 13 的四向量到 {px}"
             f"（偏离的是 {off}；点的是客户区 {spot}）")
        m = mean_rgb(px)
        need(m[1] > m[0] + 60 and m[0] < 120,
             f"勾章圆底 RGB {m}：G 没有明显大于 R（期望 G > R+60 且 R<120）—— 不是绿")
        need(max(abs(m[i] - DEFAULT_RED[i]) for i in range(3)) > 60,
             f"勾章圆底 {m} 还是默认红 {DEFAULT_RED} —— 颜色仍跟着标注色走")

        # 叉号图章：固定红（与勾互为对照，防止"全都改成绿"这种过修）
        s.click_bar("more")
        s.click_px(*more_row_center(s, MORE_ROW["cross"]), settle=0.55)
        spot2 = (1700, 700)
        s.click_px(*spot2, settle=0.6)
        img2 = s.grab()
        s.shot("am0610-case19-cross")
        px2 = ring4(img2, *spot2)
        m2 = mean_rgb(px2)
        off2 = [p for p in px2 if max(abs(p[i] - CROSS[i]) for i in range(3)) > 26]
        need(not off2,
             f"叉号图章的圆底不是固定红 {CROSS}：在圆心 {spot2} 半径 13 的四向量到 {px2}"
             f"（偏离的是 {off2}）")
        need(m2[0] > m2[1] + 60,
             f"叉章圆底 RGB {m2}：R 没有明显大于 G（期望 R > G+60）")

        return f"勾章圆底 {m}（期望 {CHECK}）；叉章圆底 {m2}（期望 {CROSS}）"


# ---- 20 记号笔滚轮改粗细（AM-0007 三轮验收） ------------------------------
@case(20, "记号笔滚轮：生效笔宽 档位×2+6 → 滚 3 格两笔差 ≥4px、反向变细、笔尖预览不再饱和")
def case_20():
    """两处口径都在 `marker_w()` / `tip_dot()` 里：

      · 生效笔宽 = 档位 × 2 + 6（一档 2px）→ 滚 3 格厚度差 ≈ 6px（判据取 ≥4px）
      · 笔尖预览 = 按本工具区间 [8, 54] 归一化到 4..18 → 滚到底/滚到顶直径明显不同
        （老公式 `(eff*2).clamp(4,18)` 从第一档就顶 18，滚轮滚一天也不变）

    厚度量法：与"落笔前那一帧"逐列做差数连续变化行数 —— 记号笔是 55% 半透明，
    落笔后颜色是 0.55×墨 + 0.45×底图，没有稳定的"笔画颜色"可匹配。
    """
    def tip_dot_px(img, cell):
        """笔尖格里白圆点的直径（面积反推）。

        格子底是强调蓝、圆点是纯白（`pal.sel_ink`），所以白像素只可能来自圆点。
        """
        n = count_pred(img, cell, lambda p: p[0] >= 250 and p[1] >= 250 and p[2] >= 250)
        return (0.0 if n <= 0 else 2.0 * (n / 3.14159265) ** 0.5), n

    with Session(TEXT_SEL) as s:
        s.click_bar("marker")
        tip = sub_cell("marker", s.bar(), "Tip")
        d0, n0 = tip_dot_px(s.grab(), tip)
        # 滚到顶：档位 3 → 24（夹住），生效 54 → 预览该到 18
        s.wheel_px(1950, 350, 25, settle=0.35)
        d1, n1 = tip_dot_px(s.grab(), tip)
        s.shot("am0610-case20-tip-max")
        need(d1 - d0 >= 6,
             f"滚到顶后笔尖预览没变大：直径 {d0:.1f}px（{n0} 白点）→ {d1:.1f}px（{n1}）"
             f"，期望 ≥ +6px（区间 4..18 归一化；老公式会一直顶在 18 —— 那是'滚了没反应'）")
        # 滚回底：档位 1，生效 8 → 预览 4
        s.wheel_px(1950, 350, -25, settle=0.35)
        d2, n2 = tip_dot_px(s.grab(), tip)
        s.shot("am0610-case20-tip-min")
        need(d1 - d2 >= 6,
             f"滚回底后笔尖预览没变小：{d1:.1f}px → {d2:.1f}px（期望 ≤ 顶 − 6px）")

        # 三笔：底 → +3 → −3，第二笔必须明显更粗、第三笔明显更细
        clean = s.grab()
        s.drag_px(1500, 400, 2050, 400, settle=0.35)
        t1 = thickness_changed(clean, s.grab(), 1780, 370, 432)
        s.wheel_px(1950, 350, 3, settle=0.3)
        s.drag_px(1500, 550, 2050, 550, settle=0.35)
        t2 = thickness_changed(clean, s.grab(), 1780, 520, 582)
        s.wheel_px(1950, 350, -3, settle=0.3)
        s.drag_px(1500, 700, 2050, 700, settle=0.35)
        t3 = thickness_changed(clean, s.grab(), 1780, 670, 732)
        s.shot("am0610-case20-three-strokes")
        need(t1 >= 4,
             f"第一笔就量不到厚度（{t1}px @ x=1780 —— 期望 ≈8px）—— 先怀疑坐标或注入")
        need(t2 - t1 >= 4,
             f"滚 3 格（+3 档 ≈ +6px）后第二笔没有明显变粗：{t1}px → {t2}px（期望 ≥ +4px）")
        need(t2 - t3 >= 4,
             f"反向滚 3 格后第三笔没有明显变细：{t2}px → {t3}px（期望 ≥ +4px）")

        return (f"笔尖预览 {d0:.1f}→{d1:.1f}→{d2:.1f}px；"
                f"三笔厚度 {t1}/{t2}/{t3}px（滚 +3 后 +{t2 - t1}px，再 −3 后 {t3}px）")


# ---------------------------------------------------------------- 排坐标错的辅助

def dump_geometry():
    print(f"屏幕 {SCREEN_W}x{SCREEN_H}")
    rows = []
    with Session(DRAW_SEL) as s:
        bar = s.bar()
        print(f"选区 {s.sel}  主条 {bar}")
        for i, k in enumerate(BAR_KINDS):
            r = bar_cell_rect(bar, i)
            rows.append(f"  #{i:02d} {BAR_LABEL[k]:<4} {r}")
        print("\n".join(rows))
        for tool in ("rect", "arrow", "pen", "marker", "mosaic", "text", "eraser"):
            s.click_bar(tool)
            (mx, mw, my, mh), edge = s.measure_sub_width(tool)
            print(f"二级条 {tool:<7} 实测 x={mx} w={mw} y={my}  预期 w={SUB_EXPECT_W[tool]}"
                  f"  描边={edge}")
            for k, r in sub_items(tool)[0]:
                print(f"    {k:<10} {r}")
        s.click_bar("text")
        s.click_px(1700, 700, settle=0.6)
        ed, eh, kind = s.editor_rect()
        print(f"输入框 {ed} 父类型={kind} hwnd={eh}")


# ---------------------------------------------------------------- 跑 / 报表

def cleanup_all():
    """用例之间别互相污染：关覆盖层、关贴图窗。"""
    h = find_overlay()
    if h:
        key_tap(VK["esc"], settle=0.3)
        if find_overlay():
            user32.PostMessageW(find_overlay(), WM_CLOSE, 0, 0)
            sleep(400)


def main():
    ap = argparse.ArgumentParser(description="截图覆盖层真机 E2E")
    ap.add_argument("--case", action="append", type=int, default=None,
                    help="只跑指定编号（可重复）")
    ap.add_argument("--list", action="store_true", help="列出用例")
    ap.add_argument("--geom", action="store_true", help="只打印量出来的几何")
    args = ap.parse_args()

    os.makedirs(EVID, exist_ok=True)

    if args.list:
        for cid, name, _ in CASES:
            print(f"{cid:>2}  {name}")
        return 0

    if args.geom:
        dump_geometry()
        cleanup_all()
        return 0

    want = set(args.case) if args.case else None
    todos = [c for c in CASES if want is None or c[0] in want]
    if not todos:
        print("没有匹配的用例")
        return 2

    if not main_hwnd():
        print("!! 主窗 AssetManager 没在跑：F1 走不了，先启动 D:\\AssetManager\\assetmanager.exe")
        return 2

    results = []
    t_all = time.time()
    for cid, name, fn in todos:
        print(f"\n===== [{cid}] {name}", flush=True)
        t0 = time.time()
        status, detail = "PASS", ""
        try:
            detail = fn() or ""
        except CaseFail as e:
            status, detail = "FAIL", str(e)
        except Exception:
            status, detail = "ERROR", traceback.format_exc(limit=3).replace("\n", " | ")
        finally:
            cleanup_all()
        dt = time.time() - t0
        if status != "PASS":
            try:
                ImageGrab.grab(bbox=(0, 0, SCREEN_W, SCREEN_H), all_screens=True).save(
                    os.path.join(EVID, f"case{cid:02d}-FAIL.png"))
            except Exception:
                pass
        print(f"----- {status} ({dt:.1f}s) {detail}", flush=True)
        results.append((cid, name, status, detail))

    print("\n" + "=" * 78)
    print(f"{'#':>3} {'结果':<6} 用例")
    print("-" * 78)
    for cid, name, status, detail in results:
        print(f"{cid:>3} {status:<6} {name}")
        if status != "PASS":
            print(f"       └─ {detail}")
    ok = sum(1 for r in results if r[2] == "PASS")
    print("=" * 78)
    print(f"合计 {len(results)} 条：PASS {ok} / FAIL {len(results) - ok}"
          f"（{time.time() - t_all:.1f}s）  证据图目录 {EVID}")
    return 0 if ok == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
