#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""诊断：F1 为什么不开覆盖层。只读 + 试按一次 F1，不改任何东西。"""
import ctypes
import time
from ctypes import wintypes

user32 = ctypes.windll.user32
user32.SetProcessDPIAware()
user32.FindWindowW.restype = wintypes.HWND

print("主窗 AssetManager:", hex(user32.FindWindowW("Tauri Window", "AssetManager") or 0))
print("覆盖层(按前):", hex(user32.FindWindowW("AMSnipNative", None) or 0))

# 前台窗口是谁
fg = user32.GetForegroundWindow()
buf = ctypes.create_unicode_buffer(256)
user32.GetWindowTextW(fg, buf, 256)
cls = ctypes.create_unicode_buffer(256)
user32.GetClassNameW(fg, cls, 256)
print(f"前台窗口: class={cls.value} title={buf.value!r}")

# 谁在跑（找 Snipaste 等截图软件）
kernel32 = ctypes.windll.kernel32


def exe_of(hwnd):
    pid = wintypes.DWORD()
    user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid.value)
    if not h:
        return f"pid={pid.value}(no-access)"
    try:
        b = ctypes.create_unicode_buffer(512)
        n = wintypes.DWORD(512)
        kernel32.QueryFullProcessImageNameW(h, 0, b, ctypes.byref(n))
        return f"pid={pid.value} {b.value}"
    finally:
        kernel32.CloseProcessHandle = getattr(kernel32, "CloseProcessHandle", kernel32.CloseHandle)
        kernel32.CloseHandle(h)


print("前台进程:", exe_of(fg))
for name in ("snipaste.exe", "Snipaste.exe", "pixpin.exe", "PixPin.exe", "fluxshot.exe"):
    h = kernel32.CreateToolhelp32Snapshot(2, 0)  # TH32CS_SNAPPROCESS
    pass
# 简单列进程名
import ctypes as c


class PROCESSENTRY32W(c.Structure):
    _fields_ = [("dwSize", c.c_ulong), ("cntUsage", c.c_ulong),
                ("th32ProcessID", c.c_ulong),
                ("th32DefaultHeapID", c.POINTER(c.c_ulong)),
                ("th32ModuleID", c.c_ulong), ("cntThreads", c.c_ulong),
                ("th32ParentProcessID", c.c_ulong), ("pcPriClassBase", c.c_long),
                ("dwFlags", c.c_ulong), ("szExeFile", c.c_wchar * 260)]


h = kernel32.CreateToolhelp32Snapshot(2, 0)
pe = PROCESSENTRY32W()
pe.dwSize = c.sizeof(PROCESSENTRY32W)
names = []
if kernel32.Process32FirstW(h, c.byref(pe)):
    while True:
        n = pe.szExeFile.lower()
        if any(k in n for k in ("snip", "pix", "shot", "asset", "flux")):
            names.append(f"{pe.szExeFile} pid={pe.th32ProcessID}")
        if not kernel32.Process32NextW(h, c.byref(pe)):
            break
kernel32.CloseHandle(h)
print("相关进程:", names or "（无截图软件/AssetManager 之外的嫌疑）")

# 试按一次 F1
user32.keybd_event(0x70, 0, 0, 0)
time.sleep(0.06)
user32.keybd_event(0x70, 0, 2, 0)
for _ in range(40):
    time.sleep(0.15)
    if user32.FindWindowW("AMSnipNative", None):
        print("覆盖层(按后): 出现了！F1 是通的")
        break
else:
    print("覆盖层(按后): 6s 内仍没有 —— F1 热键没到 AssetManager")
