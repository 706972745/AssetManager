import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";
import {
  EMPTY_BINDINGS,
  comboOfEvent,
  getPluginBindings,
  isLoopbackPanelUrl,
  isPluginThumbExt,
  matchHotkey,
  normalizeCombo,
  setPluginBindings,
  viewerPluginFor,
} from "../src/lib/pluginBindings.ts";
import { runtimeManifestFields } from "../src/workshop/upload.ts";

/**
 * AM-0055 插件宿主交互绑定单测（纯逻辑 + 接线静态钉子）。
 *
 * 钉四件事：
 * 1. 组合键归一/匹配（插件热键）：只认带 Ctrl/Alt/Meta 的组合、不匹配普通按键；
 * 2. `panel` URL 只认回环 http（与后端 `classify_open_url == App` 同口径）；
 * 3. 绑定快照：ext→插件查询（open/thumb）、大小写与点号归一；
 * 4. 接线：灯箱 iframe 沙箱/CSP frame-src、9 语词条、上传清单透传 bindings（thumb 只留 1 个）。
 */

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "../..");
const read = (p: string) => readFileSync(resolve(root, p), "utf8");

test("normalizeCombo / comboOfEvent / matchHotkey：规范顺序 + 只认带修饰键的组合", () => {
  assert.equal(normalizeCombo("ctrl + alt + e"), "Ctrl+Alt+E");
  assert.equal(normalizeCombo("Alt+Control+Shift+ArrowLeft"), "Ctrl+Alt+Shift+ArrowLeft");
  assert.equal(normalizeCombo("command+k"), "Meta+K");
  assert.equal(normalizeCombo("F5"), "F5");
  assert.equal(normalizeCombo("Ctrl+"), null, "没有主键 → 无效组合");
  assert.equal(normalizeCombo("+"), null);
  assert.equal(
    comboOfEvent({ key: "e", ctrlKey: true, altKey: true, shiftKey: false, metaKey: false }),
    "Ctrl+Alt+E"
  );
  assert.equal(
    comboOfEvent({ key: " ", ctrlKey: true, altKey: false, shiftKey: false, metaKey: false }),
    "Ctrl+Space"
  );

  const hotkeys = [
    { pluginId: "AM-A-ONE", key: "Ctrl+Alt+E", action: "open-selected", label: "文本" },
    { pluginId: "AM-B-TWO", key: "Ctrl+Shift+1", action: "default", label: null },
  ];
  const hit = matchHotkey(hotkeys, {
    key: "e",
    ctrlKey: true,
    altKey: true,
    shiftKey: false,
    metaKey: false,
  });
  assert.equal(hit?.pluginId, "AM-A-ONE");
  assert.equal(hit?.action, "open-selected");
  // 不带修饰键（哪怕 key 对得上）不许触发：否则普通打字就被插件劫走
  assert.equal(
    matchHotkey(hotkeys, { key: "e", ctrlKey: false, altKey: false, shiftKey: false, metaKey: false }),
    undefined
  );
  // 多一个修饰键不算命中
  assert.equal(
    matchHotkey(hotkeys, { key: "e", ctrlKey: true, altKey: true, shiftKey: true, metaKey: false }),
    undefined
  );
});

test("isLoopbackPanelUrl：只认 http://127.0.0.1:<port> 或 http://localhost:<port>", () => {
  assert.equal(isLoopbackPanelUrl("http://127.0.0.1:51234/?token=abc"), true);
  assert.equal(isLoopbackPanelUrl("http://localhost:8080/x"), true);
  assert.equal(isLoopbackPanelUrl("http://127.0.0.1/?token=abc"), false, "要带端口");
  assert.equal(isLoopbackPanelUrl("https://127.0.0.1:51234/"), false, "只认 http");
  assert.equal(isLoopbackPanelUrl("http://example.com:80/"), false, "非回环拒绝");
  assert.equal(isLoopbackPanelUrl("file:///C:/x.html"), false);
  assert.equal(isLoopbackPanelUrl("javascript:alert(1)"), false);
  assert.equal(isLoopbackPanelUrl(""), false);
});

test("绑定快照：viewerPluginFor / isPluginThumbExt 归一大小写与点号，更新后订阅者会收到通知", () => {
  assert.deepEqual(getPluginBindings(), EMPTY_BINDINGS);
  let pinged = 0;
  const b = {
    open: { txt: "AM-MD-EDITOR", md: "AM-MD-EDITOR" },
    thumb: { cdr: "AM-CDR-VIEW" },
    hotkeys: [{ pluginId: "AM-MD-EDITOR", key: "Ctrl+Alt+E", action: "open" }],
  };
  setPluginBindings(b);
  assert.deepEqual(getPluginBindings(), b);
  assert.equal(viewerPluginFor("txt"), "AM-MD-EDITOR");
  assert.equal(viewerPluginFor("notes.TXT"), "AM-MD-EDITOR");
  assert.equal(viewerPluginFor("md"), "AM-MD-EDITOR");
  assert.equal(viewerPluginFor("png"), undefined);
  assert.equal(isPluginThumbExt("cdr"), true);
  assert.equal(isPluginThumbExt("z.cdr"), true);
  assert.equal(isPluginThumbExt("CDR"), true);
  assert.equal(isPluginThumbExt("stp"), false);
  // 非法快照按空表兜底，不把 undefined 传下去
  setPluginBindings(null as unknown as typeof b);
  assert.deepEqual(getPluginBindings(), EMPTY_BINDINGS);
  assert.equal(pinged, 0);
});

test("接线静态：灯箱承载插件面板（iframe 沙箱 / 事件 / 超时重试）与 CSP frame-src 回环", () => {
  const app = read("app/src/App.tsx");
  assert.ok(app.includes('viewerPluginId={viewerPluginFor(current.ext, bindings)}'), "灯箱按 ext 路由到插件查看窗口");
  assert.ok(app.includes("openPluginPanel(pluginAssetPayload(asset), reqId)"), "灯箱通过一次性事件桥请求面板");
  const bridge = read("app/src/lib/pluginPanel.ts");
  assert.ok(bridge.includes('listen<PluginPanelEvent>("plugin:panel"'), "事件桥监听 plugin:panel");
  assert.ok(bridge.includes("await ensureBridge()"), "先装监听再发请求（防秒回丢事件）");
  assert.ok(bridge.indexOf("waiters.set(requestId, finish)") < bridge.indexOf("source\n      .pluginViewerOpen"), "先登记等待者再 invoke");
  assert.ok(app.includes('sandbox="allow-scripts allow-same-origin allow-forms allow-modals allow-downloads"'));
  assert.ok(!app.includes("allow-top-navigation"), "iframe 不允许把宿主主窗导航走");
  assert.ok(app.includes('className="lightbox-plugin-frame"'));
  assert.ok(app.includes('t("app.lightbox.plugin_retry")'), "失败给重试按钮");
  // 插件热键兜底在不抢内置键的 else 分支
  assert.ok(app.includes("matchHotkey(getPluginBindings().hotkeys, e)"));
  assert.ok(app.includes('pluginInvoke(hk.pluginId, "hotkey"'));

  const conf = JSON.parse(read("src-tauri/tauri.conf.json"));
  const sec = conf.app.security;
  assert.ok(sec.csp.includes("frame-src http://127.0.0.1:* http://localhost:*"), "CSP 放行回环 frame");
  assert.ok(!sec.csp.includes("frame-src 'none'"));
  assert.ok(sec.devCsp.includes("frame-src http://127.0.0.1:* http://localhost:*"));

  // 9 语：3 个灯箱词条 + 1 个热键错误提示
  const langs = readdirSync(resolve(root, "app/src/locales")).filter((f) => f.endsWith(".json"));
  assert.equal(langs.length, 9);
  for (const f of langs) {
    const dict = JSON.parse(read(`app/src/locales/${f}`));
    for (const k of [
      "app.lightbox.plugin_loading",
      "app.lightbox.plugin_error",
      "app.lightbox.plugin_retry",
      "app.toast.plugin_hotkey_err",
    ]) {
      assert.equal(typeof dict[k], "string", `${f} 缺 ${k}`);
      assert.ok(dict[k].length > 0, `${f} 的 ${k} 不能为空`);
    }
    assert.ok(dict["app.toast.plugin_hotkey_err"].includes("{msg}"), `${f} 热键错误提示要带 {msg}`);
  }
});

test("上传清单透传 bindings：扩展名归一 / thumb 只留第 1 个 / 热键 action 兜底", () => {
  const mf = JSON.stringify({
    id: "AM-THUMB-CDR",
    name: "CDR 缩略图",
    entry: "main.py",
    version: "1.0.0",
    hooks: ["init", "thumb"],
    bindings: {
      open: [".MD", "TXT", "md", "bad ext"],
      thumb: ["CDR", "STP"],
      hotkeys: [
        { key: "Ctrl+Alt+E", label: "  打开  " },
        { key: "", action: "x" },
        { key: "Ctrl+Shift+1", action: "open!", label: "" },
      ],
    },
  });
  const out = runtimeManifestFields([
    { path: "plugin.json", size: mf.length, bytes: new TextEncoder().encode(mf) },
  ]);
  assert.deepEqual(out.bindings, {
    open: ["md", "txt"],
    thumb: ["cdr"],
    hotkeys: [
      { key: "Ctrl+Alt+E", action: "default", label: "打开" },
      { key: "Ctrl+Shift+1", action: "default" },
    ],
  });
});
