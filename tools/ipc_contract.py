"""IPC 契约静态比对：前端 `invoke("am_x", {...})` 的参数名 vs Rust `fn am_x(...)` 的形参。

为什么需要它：本机 Tauri 窗口起不来，GUI 点测做不了；而 `ipc_allowlist.mjs --check`
只比对"命令名 ↔ 白名单"，**不比对参数名**。参数名对不上时 Tauri 会在运行时给
`missing required key` 或静默 `null`，前端表现为"点了没反应"，且类型检查看不出来。

规则：
  · Rust 形参里 `app: AppHandle` / `state: State<..>` 由框架注入，前端不传；
  · Tauri 2 默认把 snake_case 形参映射成 **camelCase** JS key；
  · 前端 key 必须是 Rust 形参映射后的子集（多传会被忽略，但少传会炸）。

用法：python tools/ipc_contract.py [--verbose]
退出码 0 = 没有少传/未知命令。
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC_TAURI = ROOT / "src-tauri" / "src"
APP_SRC = ROOT / "app" / "src"

INJECTED = {"app", "state", "window", "webview", "handle"}


def strip_comments(s: str) -> str:
    """去掉行注释与块注释（保留字符串里的内容不做处理 —— 参数名不会是字符串）。"""
    s = re.sub(r"/\*.*?\*/", "", s, flags=re.S)
    s = re.sub(r"(?m)^\s*//.*$", "", s)
    s = re.sub(r"//[^\n\"']*$", "", s, flags=re.M)
    return s


def camel(s: str) -> str:
    head, *rest = s.split("_")
    return head + "".join(p[:1].upper() + p[1:] for p in rest)


def rust_commands(text: str) -> dict[str, list[str]]:
    """返回 {命令名: [参数名, ...]}。只认带 #[tauri::command] 的 am_* 函数。"""
    text = strip_comments(text)
    out: dict[str, list[str]] = {}
    for m in re.finditer(
        r"#\[tauri::command\][\s\S]{0,300}?\bfn\s+(am_\w+)\s*\(", text
    ):
        name = m.group(1)
        i = m.end()  # 指向 '(' 之后
        depth = 1
        while i < len(text) and depth:
            if text[i] == "(":
                depth += 1
            elif text[i] == ")":
                depth -= 1
            i += 1
        params_src = text[m.end() : i - 1]
        params = []
        # 按顶层逗号切分
        depth = 0
        cur = ""
        for ch in params_src:
            if ch in "<([{":
                depth += 1
            elif ch in ">)]}":
                depth -= 1
            if ch == "," and depth == 0:
                params.append(cur)
                cur = ""
            else:
                cur += ch
        if cur.strip():
            params.append(cur)
        names = []
        for p in params:
            p = p.strip()
            if not p:
                continue
            nm = p.split(":")[0].strip()
            if nm.lstrip("_") in INJECTED:  # `_app: AppHandle` 也是框架注入
                continue
            names.append(nm)
        out[name] = names
    return out


def frontend_calls(text: str) -> list[tuple[str, list[str], int]]:
    """返回 [(命令名, [key...], 行号)]，只认字面量命令名的 invoke。"""
    calls = []
    for m in re.finditer(r'invoke!?\s*[<(]', text):
        start = m.start()
        line = text.count("\n", 0, start) + 1
        # 抓 invoke 之后第一个字符串字面量
        seg = text[m.end() : m.end() + 400]
        nm = re.search(r'"(am_[a-z_0-9]+)"', seg)
        if not nm:
            continue
        cmd = nm.group(1)
        # 参数对象必须**紧跟在命令名之后**（允许空白与一个逗号）。
        # 否则会把下一条语句里的对象字面量误当成参数（踩过：`invoke("am_peek_pos")`
        # 后面紧跟着 `peekMove: (x,y) => invoke(..., {x, y})`）。
        tail_start = m.end() + nm.end()
        tail = text[tail_start : tail_start + 40]
        keys: list[str] = []
        sep = re.match(r"\s*,\s*\{", tail)
        if sep:
            after = text[tail_start + sep.end() - 1 : tail_start + sep.end() - 1 + 2000]
            depth = 0
            i = 0
            while i < len(after):
                if after[i] == "{":
                    depth += 1
                elif after[i] == "}":
                    depth -= 1
                    if depth == 0:
                        break
                i += 1
            body = after[1:i]
            for km in re.finditer(r"(?:^|[,{\s])([A-Za-z_][A-Za-z0-9_]*)\s*(?::|,|\})", body):
                k = km.group(1)
                # 简写语法 `{ a, b: b ?? null }` 里的字面量表量值不算 key
                if k in ("null", "true", "false", "undefined", "NaN"):
                    continue
                if k not in keys:
                    keys.append(k)
        calls.append((cmd, keys, line))
    return calls


def main(argv):
    verbose = "--verbose" in argv
    rust: dict[str, list[str]] = {}
    for f in sorted(SRC_TAURI.rglob("*.rs")):
        for k, v in rust_commands(f.read_text(encoding="utf-8", errors="replace")).items():
            rust.setdefault(k, v)

    problems = 0
    checked = 0
    seen_cmds = set()
    for f in sorted(APP_SRC.rglob("*")):
        if f.suffix not in (".ts", ".tsx"):
            continue
        text = f.read_text(encoding="utf-8")
        for cmd, keys, line in frontend_calls(text):
            seen_cmds.add(cmd)
            checked += 1
            where = f"{f.relative_to(ROOT)}:{line}"
            if cmd not in rust:
                print(f"[未知命令] {where}  invoke(\"{cmd}\") —— Rust 里没有这个 #[tauri::command]")
                problems += 1
                continue
            allowed = {camel(p) for p in rust[cmd]}
            missing = [k for k in keys if k not in allowed and k not in ("undefined",)]
            extra = [k for k in keys if k in allowed]
            if missing:
                print(
                    f"[参数对不上] {where}  {cmd}\n"
                    f"    前端传: {keys}\n"
                    f"    后端收: {sorted(allowed)}（来自 {[p for p in rust[cmd]]}）\n"
                    f"    后端没有: {missing}"
                )
                problems += 1
            elif verbose:
                print(f"[ok] {where}  {cmd}  keys={extra}")

    print(f"\n扫到 {checked} 处 invoke，涉及 {len(seen_cmds)} 个命令；Rust 侧共 {len(rust)} 个 am_* 命令")
    print(f"问题数：{problems}")
    return 0 if problems == 0 else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
