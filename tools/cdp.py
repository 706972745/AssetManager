"""CDP 探针：连进 AssetManager 真实 WebView（`AM_CDP=1` 启动后 9222 端口）。

用途：实机验收时读 DOM、点元素、调 `window.__TAURI__.core.invoke`，不依赖像素坐标。

子命令：
    python tools/cdp.py targets                     列出所有 page target
    python tools/cdp.py eval "<js>" [--raw]          在**主窗**里求值（returnByValue）
    python tools/cdp.py file <本地js文件>            同上，js 从文件读（长脚本用这个，避免转义）
    python tools/cdp.py show <hwnd>                  强制把某个窗口显示出来（截图取证用）
    python tools/cdp.py hwnds                        列出本进程的窗口 + 可见性

`eval` 时若不是主窗（页面里没有 `.app-frame`），自动跳过隐藏的热备窗 —— 见 WORKLOG #89。
"""

from __future__ import annotations

import ctypes
import ctypes.wintypes as wt
import json
import sys
import time
import urllib.request

import websocket

PORT = 9222


def _port(argv) -> int:
    """`--port N` 覆盖默认 9222（浏览器里的前端用另一个端口）。"""
    if "--port" in argv:
        return int(argv[argv.index("--port") + 1])
    return PORT



# ------------------------------------------------------------------ CDP
def targets(port: int = PORT):
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/json", timeout=2) as r:
            return json.load(r)
    except Exception as e:
        raise SystemExit(f"连不上 CDP（{port}）：{e}；程序是不是没用 AM_CDP=1 启动？")


class Page:
    def __init__(self, target: dict):
        import os

        # 长脚本（内部有 sleep）需要更长的读超时；探活时用短的快速失败。
        tmo = float(os.environ.get("CDP_TIMEOUT", "8"))
        self.ws = websocket.create_connection(target["webSocketDebuggerUrl"], timeout=tmo)
        self._id = 0

    def send(self, method: str, **params):
        self._id += 1
        mid = self._id
        self.ws.send(json.dumps({"id": mid, "method": method, "params": params}))
        while True:
            msg = json.loads(self.ws.recv())
            if msg.get("id") == mid:
                if "error" in msg:
                    raise RuntimeError(f"{method} 失败：{msg['error']}")
                return msg.get("result", {})

    def eval(self, js: str):
        r = self.send(
            "Runtime.evaluate",
            expression=js,
            returnByValue=True,
            awaitPromise=True,
            userGesture=True,
        )
        if "exceptionDetails" in r:
            d = r["exceptionDetails"]
            raise RuntimeError(f"JS 异常：{d.get('text')} {d.get('exception', {}).get('description', '')}")
        return r.get("result", {}).get("value")

    def close(self):
        try:
            self.ws.close()
        except Exception:
            pass

    def screenshot(self, path: str) -> str:
        """整页截图存 PNG（base64 解码），返回路径。"""
        import base64
        import os

        r = self.send("Page.captureScreenshot", format="png", captureBeyondViewport=False)
        data = base64.b64decode(r["data"])
        os.makedirs(os.path.dirname(os.path.abspath(path)) or ".", exist_ok=True)
        with open(path, "wb") as f:
            f.write(data)
        return path


def find_main_page(retries: int = 40, delay: float = 0.5, port: int = PORT) -> Page:
    """主窗 = 页面里存在 `.app-frame` 的那个（title/url 全都一样，不能靠它们分辨）。"""
    last = None
    for _ in range(retries):
        try:
            for t in targets(port):
                if t.get("type") != "page":
                    continue
                try:
                    pg = Page(t)
                except Exception as e:  # 连不上就换下一个
                    last = e
                    continue
                try:
                    if pg.eval("!!document.querySelector('.app-frame')"):
                        return pg
                except Exception as e:
                    last = e
                pg.close()
        except SystemExit:
            pass
        time.sleep(delay)
    raise SystemExit(f"找不到主窗（页面里没有 .app-frame）。最后一次错误：{last}")


# ------------------------------------------------------------------ 窗口
user32 = ctypes.WinDLL("user32", use_last_error=True)


def app_hwnds():
    import subprocess

    pids = set()
    for line in subprocess.run(
        ["tasklist", "/FO", "CSV", "/NH"], capture_output=True, text=True
    ).stdout.splitlines():
        if "assetmanager" in line.lower():
            try:
                pids.add(int(line.split('","')[1]))
            except Exception:
                pass
    out = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def cb(h, _l):
        pid = wt.DWORD()
        user32.GetWindowThreadProcessId(h, ctypes.byref(pid))
        if pid.value in pids:
            n = user32.GetWindowTextLengthW(h)
            b = ctypes.create_unicode_buffer(n + 1)
            user32.GetWindowTextW(h, b, n + 1)
            r = wt.RECT()
            user32.GetWindowRect(h, ctypes.byref(r))
            out.append(
                {
                    "hwnd": h,
                    "pid": pid.value,
                    "visible": bool(user32.IsWindowVisible(h)),
                    "rect": (r.left, r.top, r.right - r.left, r.bottom - r.top),
                    "title": b.value,
                }
            )
        return True

    user32.EnumWindows(cb, 0)
    return out


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 1
    cmd = argv[1]
    port = _port(argv)

    if cmd == "targets":
        for t in targets(port):
            print(f"{t.get('type'):<8} {t.get('id','')[:8]}  {t.get('url','')[:60]}  {t.get('title','')!r}")
        return 0

    if cmd == "hwnds":
        for w in app_hwnds():
            print(
                f"hwnd={w['hwnd']:>10} pid={w['pid']:>6} vis={w['visible']!s:<5} "
                f"rect={w['rect']} title={w['title']!r}"
            )
        return 0

    if cmd == "show":
        hwnd = int(argv[2])
        user32.ShowWindow(hwnd, 9)  # SW_RESTORE
        user32.SetForegroundWindow(hwnd)
        time.sleep(0.4)
        print(f"shown hwnd={hwnd} visible={bool(user32.IsWindowVisible(hwnd))}")
        return 0

    if cmd == "screenshot":
        pg = find_main_page(port=port)
        out = argv[2]
        pg.screenshot(out)
        pg.close()
        import os

        print(f"saved {out} {os.path.getsize(out)} bytes")
        return 0

    if cmd == "eval":
        js = argv[2]
    elif cmd == "file":
        with open(argv[2], encoding="utf-8") as f:
            js = f.read()
    else:
        print(f"未知子命令 {cmd}")
        return 1

    pg = find_main_page(port=port)
    v = pg.eval(js)
    pg.close()
    if "--raw" in argv:
        print(v)
    else:
        print(json.dumps(v, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
