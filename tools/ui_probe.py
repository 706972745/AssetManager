"""实机 UI 探针：纯 ctypes 调 Win32 / GDI，不依赖第三方包。

用途：在真实桌面上驱动 AssetManager 做验收（截图 → 看图 → 点击 → 再截图）。
为什么不用 pyautogui / PIL：本机没有装，且 `Add-Type`（.NET 编译）被安全策略禁止；
ctypes 走的是 stdlib，能过。

子命令：
    python tools/ui_probe.py windows [子串]      列出可见窗口（标题 + 位置 + 尺寸）
    python tools/ui_probe.py shot <out.bmp> [--window 子串] [--rect l,t,w,h]
    python tools/ui_probe.py click <x> <y> [--double] [--right]
    python tools/ui_probe.py move <x> <y>
    python tools/ui_probe.py key <VK名> [--ctrl] [--shift] [--alt]
    python tools/ui_probe.py type <文本>
    python tools/ui_probe.py activate <子串>     把窗口提到前台

坐标一律是**屏幕绝对坐标**（截图左上角为基准，用 --rect 时请自己加上偏移）。
DPI：进程启动即声明 per-monitor aware，保证坐标与物理像素一致。
"""

from __future__ import annotations

import ctypes
import ctypes.wintypes as wt
import struct
import sys
import time

user32 = ctypes.WinDLL("user32", use_last_error=True)
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)

# ---- DPI：必须在任何窗口/坐标调用之前 --------------------------------------
try:
    ctypes.WinDLL("shcore").SetProcessDpiAwareness(2)  # PROCESS_PER_MONITOR_DPI_AWARE
except Exception:
    try:
        user32.SetProcessDPIAware()
    except Exception:
        pass

SRCCOPY = 0x00CC0020
HORZRES = 8
VERTRES = 10


# ---------------------------------------------------------------- 窗口枚举
def list_windows(needle: str | None = None):
    out = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def _cb(hwnd, _lparam):
        if not user32.IsWindowVisible(hwnd):
            return True
        n = user32.GetWindowTextLengthW(hwnd)
        if n == 0:
            return True
        buf = ctypes.create_unicode_buffer(n + 1)
        user32.GetWindowTextW(hwnd, buf, n + 1)
        title = buf.value
        if needle and needle.lower() not in title.lower():
            return True
        r = wt.RECT()
        user32.GetWindowRect(hwnd, ctypes.byref(r))
        cls = ctypes.create_unicode_buffer(256)
        user32.GetClassNameW(hwnd, cls, 256)
        out.append(
            {
                "hwnd": hwnd,
                "title": title,
                "class": cls.value,
                "rect": (r.left, r.top, r.right - r.left, r.bottom - r.top),
            }
        )
        return True

    user32.EnumWindows(_cb, 0)
    return out


def find_window(needle: str):
    wins = [w for w in list_windows(needle) if w["rect"][2] > 100 and w["rect"][3] > 100]
    if not wins:
        raise SystemExit(f"找不到标题含 `{needle}` 的可见窗口")
    # 面积最大的那个通常才是主窗体（不是 tooltip / 影子窗）
    wins.sort(key=lambda w: w["rect"][2] * w["rect"][3], reverse=True)
    return wins[0]


def activate(needle: str):
    w = find_window(needle)
    user32.ShowWindow(w["hwnd"], 9)  # SW_RESTORE
    user32.SetForegroundWindow(w["hwnd"])
    time.sleep(0.35)
    return w


# ---------------------------------------------------------------- 截图
class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [
        ("biSize", wt.DWORD),
        ("biWidth", wt.LONG),
        ("biHeight", wt.LONG),
        ("biPlanes", wt.WORD),
        ("biBitCount", wt.WORD),
        ("biCompression", wt.DWORD),
        ("biSizeImage", wt.DWORD),
        ("biXPelsPerMeter", wt.LONG),
        ("biYPelsPerMeter", wt.LONG),
        ("biClrUsed", wt.DWORD),
        ("biClrImportant", wt.DWORD),
    ]


def grab(x: int, y: int, w: int, h: int, path: str, scale: int = 1) -> str:
    hdc_screen = user32.GetDC(0)
    if not hdc_screen:
        raise SystemExit("GetDC(0) 失败")
    memdc = gdi32.CreateCompatibleDC(hdc_screen)
    bmp = gdi32.CreateCompatibleBitmap(hdc_screen, w, h)
    old = gdi32.SelectObject(memdc, bmp)
    if not gdi32.BitBlt(memdc, 0, 0, w, h, hdc_screen, x, y, SRCCOPY):
        raise SystemExit(f"BitBlt 失败 err={ctypes.get_last_error()}")

    bi = BITMAPINFOHEADER()
    bi.biSize = ctypes.sizeof(BITMAPINFOHEADER)
    bi.biWidth = w
    bi.biHeight = h  # 正数 = bottom-up，与 BMP 文件格式一致
    bi.biPlanes = 1
    bi.biBitCount = 32
    bi.biCompression = 0  # BI_RGB

    stride = w * 4
    buf = ctypes.create_string_buffer(stride * h)
    got = gdi32.GetDIBits(memdc, bmp, 0, h, buf, ctypes.byref(bi), 0)
    if got == 0:
        raise SystemExit("GetDIBits 失败")

    gdi32.SelectObject(memdc, old)
    gdi32.DeleteObject(bmp)
    gdi32.DeleteDC(memdc)
    user32.ReleaseDC(0, hdc_screen)

    import os

    os.makedirs(os.path.dirname(os.path.abspath(path)) or ".", exist_ok=True)

    # 降采样（最近邻）：看图工具对 >8MB 的图会拒绝，而全屏 2560x1600x32bpp = 16MB。
    if scale > 1:
        sw, sh = w // scale, h // scale
        src = ctypes.string_at(ctypes.addressof(buf), len(buf))
        dst_rows = []
        row_bytes_src = w * 4
        for row in range(sh):
            base = row * scale * row_bytes_src
            dst_rows.append(
                b"".join(
                    src[base + col * scale * 4 : base + col * scale * 4 + 4]
                    for col in range(sw)
                )
            )
        newbuf = b"".join(dst_rows)
        buf = ctypes.create_string_buffer(newbuf, len(newbuf))
        w, h = sw, sh

    file_hdr = struct.pack("<2sIHHI", b"BM", 14 + 40 + len(buf), 0, 0, 54)
    info_hdr = struct.pack("<IiiHHIIiiII", 40, w, h, 1, 32, 0, len(buf), 0, 0, 0, 0)
    with open(path, "wb") as f:
        f.write(file_hdr)
        f.write(info_hdr)
        f.write(buf)
    return path


# ---------------------------------------------------------------- 输入
def move(x: int, y: int):
    user32.SetCursorPos(int(x), int(y))
    time.sleep(0.05)


def click(x: int, y: int, double: bool = False, right: bool = False):
    move(x, y)
    down, up = (0x0008, 0x0010) if right else (0x0002, 0x0004)
    for _ in range(2 if double else 1):
        user32.mouse_event(down, 0, 0, 0, 0)
        time.sleep(0.03)
        user32.mouse_event(up, 0, 0, 0, 0)
        time.sleep(0.06)


VK = {
    "RETURN": 0x0D, "ENTER": 0x0D, "ESC": 0x1B, "ESCAPE": 0x1B, "TAB": 0x09,
    "SPACE": 0x20, "BACK": 0x08, "DELETE": 0x2E, "HOME": 0x24, "END": 0x23,
    "UP": 0x26, "DOWN": 0x28, "LEFT": 0x25, "RIGHT": 0x27, "PGUP": 0x21, "PGDN": 0x22,
    "F2": 0x71, "F5": 0x74, "F12": 0x7B,
}


def key(name: str, ctrl=False, shift=False, alt=False):
    vk = VK.get(name.upper())
    if vk is None:
        if len(name) == 1:
            vk = ord(name.upper())
        else:
            raise SystemExit(f"未知按键 {name}")
    mods = []
    if ctrl:
        mods.append(0x11)
    if shift:
        mods.append(0x10)
    if alt:
        mods.append(0x12)
    for m in mods:
        user32.keybd_event(m, 0, 0, 0)
        time.sleep(0.02)
    user32.keybd_event(vk, 0, 0, 0)
    time.sleep(0.03)
    user32.keybd_event(vk, 0, 2, 0)
    for m in reversed(mods):
        user32.keybd_event(m, 0, 2, 0)
        time.sleep(0.02)
    time.sleep(0.1)


class KEYBDINPUT(ctypes.Structure):
    _fields_ = [("wVk", wt.WORD), ("wScan", wt.WORD), ("dwFlags", wt.DWORD),
                ("time", wt.DWORD), ("dwExtraInfo", ctypes.POINTER(wt.ULONG))]


class INPUT(ctypes.Structure):
    class _U(ctypes.Union):
        _fields_ = [("ki", KEYBDINPUT), ("pad", ctypes.c_byte * 32)]

    _anonymous_ = ("u",)
    _fields_ = [("type", wt.DWORD), ("u", _U)]


def type_text(text: str):
    """逐字符发 unicode 扫描码（KEYEVENTF_UNICODE），中文也能打。"""
    KEYEVENTF_UNICODE = 0x0004
    KEYEVENTF_KEYUP = 0x0002
    for ch in text:
        code = ord(ch)
        for flags in (KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP):
            inp = INPUT()
            inp.type = 1  # INPUT_KEYBOARD
            inp.ki = KEYBDINPUT(0, code, flags, 0, None)
            user32.SendInput(1, ctypes.byref(inp), ctypes.sizeof(INPUT))
            time.sleep(0.008)
        time.sleep(0.012)


# ---------------------------------------------------------------- CLI
def main(argv: list[str]):
    if len(argv) < 2:
        print(__doc__)
        return 1
    cmd = argv[1]

    def opt(name, default=None):
        if name in argv:
            i = argv.index(name)
            if i + 1 < len(argv):
                return argv[i + 1]
        return default

    if cmd == "windows":
        needle = argv[2] if len(argv) > 2 and not argv[2].startswith("-") else None
        wins = list_windows(needle)
        for w in wins:
            x, y, ww, hh = w["rect"]
            print(f"{w['hwnd']:>10}  {x:>5},{y:>5}  {ww:>5}x{hh:<5}  {w['class']:<28} {w['title']}")
        print(f"-- {len(wins)} 个窗口")
        return 0

    if cmd == "shot":
        out = argv[2]
        needle = opt("--window")
        rect = opt("--rect")
        if rect:
            l, t, w_, h_ = [int(v) for v in rect.split(",")]
        elif needle:
            win = find_window(needle)
            l, t, w_, h_ = win["rect"]
            print(f"window: {win['title']}")
        else:
            l, t = 0, 0
            w_ = user32.GetSystemMetrics(0)
            h_ = user32.GetSystemMetrics(1)
        grab(l, t, w_, h_, out, scale=int(opt("--scale", "1")))
        import os
        print(f"saved {out}  {w_}x{h_}  {os.path.getsize(out)} bytes")
        return 0

    if cmd in ("click", "move"):
        x, y = int(argv[2]), int(argv[3])
        if cmd == "move":
            move(x, y)
        else:
            click(x, y, double="--double" in argv, right="--right" in argv)
        print(f"{cmd} {x},{y}")
        return 0

    if cmd == "key":
        key(argv[2], ctrl="--ctrl" in argv, shift="--shift" in argv, alt="--alt" in argv)
        print(f"key {argv[2]}")
        return 0

    if cmd == "type":
        type_text(argv[2])
        print(f"typed {len(argv[2])} chars")
        return 0

    if cmd == "activate":
        w = activate(argv[2])
        print(f"activated: {w['title']} rect={w['rect']}")
        return 0

    print(f"未知子命令 {cmd}")
    print(__doc__)
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
