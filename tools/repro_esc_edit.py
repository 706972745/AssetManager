# -*- coding: utf-8 -*-
"""决定性实验：物理注入的 Esc 键，在「属主 EDIT 持焦点」时到底走到哪？

复刻 AssetManager 截图覆盖层的真实结构：
  1. WS_POPUP 覆盖层（自己的类 + wnd_proc）；
  2. WS_POPUP 的 EDIT（owner = 覆盖层，不是 child），SetFocus 到 EDIT；
  3. 消息循环 GetMessage/TranslateMessage/DispatchMessage，
     每次 dispatch 后做 GetAsyncKeyState(VK_ESCAPE) 轮询（和 snip_native.rs 一致）；
  4. 1.5s 后 keybd_event 注入 Esc（与 tools/e2e_snip_full.py 的 key_tap 同款）；
  5. EDIT 用 SetWindowLongPtrW(GWLP_WNDPROC) 子类化，记录它收到的每条键消息
     以及它把什么交给 DefWindowProc。

输出：每条消息一行（目标窗口、消息号、wParam、来源标签），
最后打印「覆盖层是否还活着 / EDIT 是否还活着 / 轮询是否探到 Esc」。
"""
import ctypes
import time
from ctypes import wintypes

user32 = ctypes.windll.user32
user32.SetProcessDPIAware()
kernel32 = ctypes.windll.kernel32

# ---- 统一签名：64 位下 WPARAM/LPARAM 是指针宽度，不设 argtypes 会截断/溢出 ----
user32.DefWindowProcW.argtypes = [wintypes.HWND, ctypes.c_uint,
                                  wintypes.WPARAM, wintypes.LPARAM]
user32.DefWindowProcW.restype = ctypes.c_ssize_t
user32.CallWindowProcW.argtypes = [ctypes.c_void_p, wintypes.HWND, ctypes.c_uint,
                                   wintypes.WPARAM, wintypes.LPARAM]
user32.CallWindowProcW.restype = ctypes.c_ssize_t
user32.GetWindowLongPtrW.argtypes = [wintypes.HWND, ctypes.c_int]
user32.GetWindowLongPtrW.restype = ctypes.c_ssize_t
user32.SetWindowLongPtrW.argtypes = [wintypes.HWND, ctypes.c_int, ctypes.c_ssize_t]
user32.SetWindowLongPtrW.restype = ctypes.c_ssize_t
user32.GetMessageW.restype = ctypes.c_int
user32.DispatchMessageW.restype = ctypes.c_ssize_t
user32.TranslateMessage.restype = ctypes.c_int
user32.GetAsyncKeyState.argtypes = [ctypes.c_int]
user32.GetAsyncKeyState.restype = ctypes.c_short
user32.GetFocus.restype = wintypes.HWND
user32.GetForegroundWindow.restype = wintypes.HWND
user32.IsWindow.restype = wintypes.BOOL

WM_KEYDOWN = 0x0100
WM_KEYUP = 0x0101
WM_CHAR = 0x0102
WM_SYSKEYDOWN = 0x0104
WM_COMMAND = 0x0111
WM_PARENTNOTIFY = 0x0210
WM_IME_STARTCOMPOSITION = 0x010D
GWLP_WNDPROC = -4

NAMES = {
    WM_KEYDOWN: "WM_KEYDOWN",
    WM_KEYUP: "WM_KEYUP",
    WM_CHAR: "WM_CHAR",
    WM_SYSKEYDOWN: "WM_SYSKEYDOWN",
    WM_COMMAND: "WM_COMMAND",
    WM_PARENTNOTIFY: "WM_PARENTNOTIFY",
    WM_IME_STARTCOMPOSITION: "WM_IME_STARTCOMP",
}


def tag_of(msg):
    return NAMES.get(msg, hex(msg))


OVERLAY_CLASS = "AMReproOverlayWnd"
KEY_MSGS = range(0x0100, 0x010F)


def is_keyish(m):
    return m in (WM_KEYDOWN, WM_KEYUP, WM_CHAR, WM_SYSKEYDOWN,
                 WM_COMMAND, WM_PARENTNOTIFY) or 0x010D <= m <= 0x010F


@ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wintypes.HWND, ctypes.c_uint,
                    wintypes.WPARAM, wintypes.LPARAM)
def overlay_proc(h, msg, w, l):
    if is_keyish(msg):
        print(f"[overlay wnd_proc] hwnd={h:#x} msg={tag_of(msg)} w={w:#x}")
    return user32.DefWindowProcW(h, msg, w, l)


# --- EDIT 子类化：记录进来的键消息，原样转给真正的 EDIT proc ---
orig_edit_proc = [0]
edit_hwnd = [0]


@ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wintypes.HWND, ctypes.c_uint,
                    wintypes.WPARAM, wintypes.LPARAM)
def edit_subclass(h, msg, w, l):
    if is_keyish(msg):
        print(f"[EDIT subclass]    hwnd={h:#x} msg={tag_of(msg)} w={w:#x}"
              f" focus={user32.GetFocus():#x}")
    r = user32.CallWindowProcW(orig_edit_proc[0], h, msg, w, l)
    if is_keyish(msg):
        print(f"[EDIT subclass]    -> ret={r}")
    return r


def main():
    hinst = kernel32.GetModuleHandleW(None)

    class WNDCLASSW(ctypes.Structure):
        _fields_ = [
            ("style", ctypes.c_uint),
            ("lpfnWndProc", ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wintypes.HWND,
                                               ctypes.c_uint, wintypes.WPARAM,
                                               wintypes.LPARAM)),
            ("cbClsExtra", ctypes.c_int),
            ("cbWndExtra", ctypes.c_int),
            ("hInstance", wintypes.HINSTANCE),
            ("hIcon", wintypes.HICON),
            ("hCursor", wintypes.HANDLE),
            ("hbrBackground", wintypes.HBRUSH),
            ("lpszMenuName", wintypes.LPCWSTR),
            ("lpszClassName", wintypes.LPCWSTR),
        ]

    wc = WNDCLASSW()
    wc.lpfnWndProc = overlay_proc
    wc.hInstance = hinst
    wc.lpszClassName = OVERLAY_CLASS
    wc.hCursor = user32.LoadCursorW(None, 32512)
    atom = user32.RegisterClassW(ctypes.byref(wc))
    assert atom, "RegisterClassW failed"

    # 1) 覆盖层：WS_POPUP，屏幕中间
    overlay = user32.CreateWindowExW(
        0, OVERLAY_CLASS, "AM Repro Overlay", 0x80000000,  # WS_POPUP
        100, 100, 800, 600, None, None, hinst, None)
    assert overlay, "CreateWindowExW overlay failed"
    user32.ShowWindow(overlay, 5)  # SW_SHOW

    # 2) EDIT：WS_POPUP + WS_VISIBLE + WS_BORDER + ES_AUTOHSCROLL，owner=overlay
    edit = user32.CreateWindowExW(
        0x00000080,  # WS_EX_TOPMOST
        "EDIT", None,
        0x80000000 | 0x10000000 | 0x00800000 | 0x80,  # POPUP|VISIBLE|BORDER|AUTOHSCROLL
        300, 300, 200, 30, overlay, None, hinst, None)
    assert edit, "CreateWindowExW edit failed"
    user32.ShowWindow(edit, 5)
    edit_hwnd[0] = edit

    # 3) 子类化 EDIT，抓它收到的原始消息
    orig_edit_proc[0] = ctypes.c_void_p(user32.GetWindowLongPtrW(edit, GWLP_WNDPROC))
    user32.SetWindowLongPtrW(edit, GWLP_WNDPROC,
                             ctypes.cast(edit_subclass, ctypes.c_void_p).value)

    # 4) 前台 + 焦点：SetForegroundWindow 常需要一把 Alt 钥匙
    user32.keybd_event(0x12, 0, 0, 0)   # Alt down
    user32.keybd_event(0x12, 0, 2, 0)   # Alt up
    user32.SetForegroundWindow(overlay)
    time.sleep(0.15)
    user32.SetFocus(edit)
    fg = user32.GetForegroundWindow()
    print(f"=== setup done: overlay={overlay:#x} edit={edit:#x} "
          f"fg={fg:#x} focus={user32.GetFocus():#x} ===")
    assert user32.GetFocus() == edit, "焦点没落在 EDIT 上，实验前置不成立"

    # 5) 1.5s 后物理注入 Esc（key_tap 同款：down, 50ms, up）
    user32.SetTimer(overlay, 1, 1500, None)
    fired = [False]

    # 6) 消息循环 + 轮询（snip_native.rs 同款）
    poll_saw_esc = [0]

    class MSG(ctypes.Structure):
        _fields_ = [("hwnd", wintypes.HWND), ("message", ctypes.c_uint),
                    ("wParam", wintypes.WPARAM), ("lParam", wintypes.LPARAM),
                    ("time", ctypes.c_uint), ("pt", wintypes.POINT)]

    msg = MSG()
    end = time.time() + 4.0
    while time.time() < end:
        r = user32.GetMessageW(ctypes.byref(msg), None, 0, 0)
        if r <= 0:
            break
        if is_keyish(msg.message):
            who = "EDIT" if msg.hwnd == edit else ("OVERLAY" if msg.hwnd == overlay else hex(msg.hwnd or 0))
            print(f"[loop dispatch]    -> {who} msg={tag_of(msg.message)} w={msg.wParam:#x}")
        if msg.message == 0x0113 and not fired[0]:  # WM_TIMER：注入 Esc
            fired[0] = True
            print("=== injecting Esc via keybd_event (focus on EDIT) ===")
            user32.keybd_event(0x1B, 0, 0, 0)
            time.sleep(0.05)
            user32.keybd_event(0x1B, 0, 2, 0)
        user32.TranslateMessage(ctypes.byref(msg))
        user32.DispatchMessageW(ctypes.byref(msg))
        # 轮询：snip_native.rs 同款（含 transition 位）
        s = user32.GetAsyncKeyState(0x1B)
        if s < 0 or (s & 1):
            poll_saw_esc[0] += 1

    print("=== RESULT ===")
    print(f"overlay alive: {user32.IsWindow(overlay)}")
    print(f"edit alive:    {user32.IsWindow(edit)}")
    print(f"poll saw esc:  {poll_saw_esc[0]} 次")
    user32.PostQuitMessage(0)


if __name__ == "__main__":
    main()
