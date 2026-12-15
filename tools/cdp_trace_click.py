"""复现「点分组 → React 树崩掉」，并抓控制台异常原文。

用法：python tools/cdp_trace_click.py [名称] [端口]
默认点「精选」。
"""

import json
import sys
import time
import urllib.request

import websocket

name = sys.argv[1] if len(sys.argv) > 1 else "精选"
port = int(sys.argv[2]) if len(sys.argv) > 2 else 9223

ts = json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json", timeout=3))
t = [x for x in ts if "5199" in (x.get("url") or "")][0]
ws = websocket.create_connection(t["webSocketDebuggerUrl"], timeout=10)

_id = 0
events = []


def send(method, **params):
    global _id
    _id += 1
    mid = _id
    ws.send(json.dumps({"id": mid, "method": method, "params": params}))
    while True:
        m = json.loads(ws.recv())
        if m.get("id") == mid:
            return m.get("result", {})
        if "method" in m:
            events.append(m)


def pump(seconds):
    ws.settimeout(0.3)
    end = time.time() + seconds
    while time.time() < end:
        try:
            m = json.loads(ws.recv())
        except Exception:
            continue
        if "method" in m:
            events.append(m)


send("Runtime.enable")
send("Log.enable")
send("Page.enable")
send("Page.reload", ignoreCache=True)
pump(4)

state = send(
    "Runtime.evaluate",
    expression="({frame:!!document.querySelector('.app-frame'), rows:document.querySelectorAll('.tag-row').length})",
    returnByValue=True,
)
print("after reload:", state.get("result", {}).get("value"))


click_js = (
    "(() => { const r=[...document.querySelectorAll('.tag-row')].find(x=>"
    "(x.querySelector('.tag-row-name')||{}).textContent===" + json.dumps(name) + ");"
    " if(!r) return 'row not found'; r.click(); return 'clicked'; })()"
)
r = send("Runtime.evaluate", expression=click_js, returnByValue=True)
print("click:", r.get("result", {}).get("value"))
pump(2.5)

after = send(
    "Runtime.evaluate",
    expression="({frame:!!document.querySelector('.app-frame'), bodyLen:document.body.innerHTML.length, text:(document.body.innerText||'').slice(0,200)})",
    returnByValue=True,
)
print("after click:", after.get("result", {}).get("value"))

print("\n--- console / errors ---")
for e in events:
    m = e.get("method")
    p = e.get("params", {})
    if m == "Runtime.consoleAPICalled":
        args = " ".join(str(a.get("value", a.get("description", ""))) for a in p.get("args", []))
        print(f"[console.{p.get('type')}] {args[:600]}")
    elif m == "Runtime.exceptionThrown":
        d = p.get("exceptionDetails", {})
        ex = d.get("exception", {})
        print(f"[exception] {d.get('text')} :: {ex.get('description', '')[:800]}")
    elif m == "Log.entryAdded":
        en = p.get("entry", {})
        if en.get("level") in ("error", "warning"):
            print(f"[log.{en.get('level')}] {en.get('text', '')[:600]}")
