import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";
import {
  DANGEROUS_PERMS,
  DENIED_EXTS,
  MAX_NAME,
  PERMS,
  buildManifest,
  createUploadGate,
  pickedFromApp,
  readManifest,
  runtimeManifestFields,
  safeRelPath,
  validatePlugin,
  type PickedFile,
  type PluginForm,
} from "../src/workshop/upload.ts";
import {
  addUploads,
  clearDoneUploads,
  dropUpload,
  patchUpload,
  pendingCount,
  readStore,
  resetStore,
} from "../src/workshop/submissions.ts";

/**
 * 上传纯逻辑单测（AM-0048 · M4）。
 *
 * 钉住三件事：
 * 1. **权限表不漂**：`PERMS` 与 `src-tauri/src/perms.rs` 逐项相等、`DANGEROUS_PERMS` 与
 *    `src-tauri/src/api.rs` 逐项相等（改了一边没改另一边 → 这里红；registry 校验按同一张表）；
 * 2. `validatePlugin` 正例 / 各负例（与 `.github/scripts/validate_plugins.py` 同口径）；
 * 3. `buildManifest` / `readManifest`：AM 的 plugin.json 字段（interpreter / summary /
 *    description、菜单 `on` 只认 `asset` / `plugin`）与市场字段（brief / detail / author /
 *    files / official:false）两套并存且互不覆盖。
 */

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO = resolve(HERE, "..", "..");

function rustStringList(file: string, constName: string): string[] {
  const src = readFileSync(resolve(REPO, "src-tauri", "src", file), "utf8");
  const re = new RegExp(`pub const ${constName}[^=]*=\\s*&\\[([\\s\\S]*?)\\];`);
  const m = src.match(re);
  assert.ok(m, `找不到 ${file} 里的 ${constName}`);
  const body = m[1];
  return [...body.matchAll(/"([^"]+)"/g)].map((x) => x[1]);
}

test("PERMS 与 src-tauri/src/perms.rs 的 19 项逐项相等（顺序也一致）", () => {
  const rust = rustStringList("perms.rs", "PERMS");
  assert.equal(rust.length, 19, "perms.rs 定稿 19 项");
  assert.deepEqual([...PERMS], rust);
});

test("DANGEROUS_PERMS 与 src-tauri/src/api.rs 逐项相等", () => {
  const rust = rustStringList("api.rs", "DANGEROUS_PERMS");
  assert.deepEqual([...DANGEROUS_PERMS], rust);
  assert.deepEqual([...DANGEROUS_PERMS], ["write:plugins", "write:settings"]);
});

test("DENIED_EXTS 与 registry 校验脚本的 6 类一致", () => {
  assert.deepEqual([...DENIED_EXTS].sort(), [".com", ".lnk", ".msi", ".pif", ".reg", ".scr"]);
});

function form(over: Partial<PluginForm> = {}): PluginForm {
  return {
    id: "AM-DEMO-HELLO",
    name: "演示插件",
    entry: "main.py",
    version: "1.0.0",
    apiLevel: 1,
    permissions: [],
    brief: "一句话简介",
    detail: "详细说明",
    runtime: "python",
    lang: "zh-CN",
    minAppVersion: "",
    ...over,
  };
}

function bytesOf(text: string): Uint8Array {
  return new TextEncoder().encode(text);
}

function file(path: string, bytes: Uint8Array): PickedFile {
  return { path, size: bytes.length, bytes };
}

function filesOf(entries: [string, string][]): PickedFile[] {
  return entries.map(([p, s]) => file(p, bytesOf(s)));
}

const GOOD_FILES = filesOf([
  ["plugin.json", '{"id":"AM-DEMO-HELLO","name":"演示插件","entry":"main.py","interpreter":"python"}'],
  ["main.py", "print('hi')\n"],
  ["lib/util.py", "X = 1\n"],
]);

const errKeys = (issues: { level: string; key: string }[]) =>
  issues.filter((i) => i.level === "error").map((i) => i.key);
const warnKeys = (issues: { level: string; key: string }[]) =>
  issues.filter((i) => i.level === "warn").map((i) => i.key);

test("validatePlugin：正例 0 错；apiLevel=1 无警告", () => {
  const issues = validatePlugin(form(), GOOD_FILES);
  assert.deepEqual(errKeys(issues), []);
});

test("validatePlugin：id 必须 AM-XXX-XXX（FM 前缀与超长都拒）", () => {
  for (const bad of ["FM-DEMO-HELLO", "am-demo-hello", "AM-DEMO", "AM-DEMO-HELLO-X", "AM-DEMO_HELLO", ""]) {
    assert.ok(errKeys(validatePlugin(form({ id: bad }), GOOD_FILES)).includes("uploadErrId"), bad);
  }
  assert.equal(validatePlugin(form({ id: "AM-A-B" }), GOOD_FILES).filter((i) => i.key === "uploadErrId").length, 0);
  const long = "AM-" + "A".repeat(20) + "-" + "B".repeat(20); // 44 > 40
  assert.ok(errKeys(validatePlugin(form({ id: long }), GOOD_FILES)).includes("uploadErrId"));
});

test("validatePlugin：name 非空且 ≤ 25 字（按字符数，中文一字算一个）", () => {
  assert.ok(errKeys(validatePlugin(form({ name: "   " }), GOOD_FILES)).includes("uploadErrName"));
  const ok = "名".repeat(MAX_NAME);
  assert.deepEqual(errKeys(validatePlugin(form({ name: ok }), GOOD_FILES)), []);
  const long = "名".repeat(MAX_NAME + 1);
  assert.ok(errKeys(validatePlugin(form({ name: long }), GOOD_FILES)).includes("uploadErrNameLong"));
});

test("validatePlugin：version / brief / detail / apiLevel", () => {
  assert.ok(errKeys(validatePlugin(form({ version: "1.0" }), GOOD_FILES)).includes("uploadErrVersion"));
  assert.ok(errKeys(validatePlugin(form({ brief: "" }), GOOD_FILES)).includes("uploadErrBrief"));
  assert.ok(errKeys(validatePlugin(form({ brief: "x".repeat(201) }), GOOD_FILES)).includes("uploadErrBrief"));
  assert.ok(errKeys(validatePlugin(form({ detail: "x".repeat(1001) }), GOOD_FILES)).includes("uploadErrDetail"));
  assert.ok(errKeys(validatePlugin(form({ apiLevel: 0 }), GOOD_FILES)).includes("uploadErrApiLevel"));
  assert.ok(errKeys(validatePlugin(form({ apiLevel: 1.5 }), GOOD_FILES)).includes("uploadErrApiLevel"));
  const warn = validatePlugin(form({ apiLevel: 2 }), GOOD_FILES);
  assert.deepEqual(errKeys(warn), []);
  assert.ok(warnKeys(warn).includes("uploadErrApiLevelHigh"));
});

test("validatePlugin：权限白名单（未知权限 → 错；重复 → 警告）", () => {
  const bad = validatePlugin(form({ permissions: ["read:assets", "write:fonts"] }), GOOD_FILES);
  assert.ok(errKeys(bad).includes("uploadErrPerms"));
  const dup = validatePlugin(form({ permissions: ["read:assets", "read:assets"] }), GOOD_FILES);
  assert.deepEqual(errKeys(dup), []);
  assert.ok(warnKeys(dup).includes("uploadErrPermsDup"));
  const all = validatePlugin(form({ permissions: [...PERMS] }), GOOD_FILES);
  assert.deepEqual(errKeys(all), []);
});

test("validatePlugin：entry 必须在 files 里、后缀合法、路径安全", () => {
  assert.ok(errKeys(validatePlugin(form({ entry: "../main.py" }), GOOD_FILES)).includes("uploadErrEntryPath"));
  assert.ok(
    errKeys(validatePlugin(form({ entry: "missing.py" }), GOOD_FILES)).includes("uploadErrEntryMissing"),
  );
  const txt = filesOf([["main.txt", "x"], ["plugin.json", "{}"]]);
  assert.ok(errKeys(validatePlugin(form({ entry: "main.txt" }), txt)).includes("uploadErrEntryExt"));
  // .exe 入口合法
  const exe = filesOf([["app.exe", "MZ"], ["plugin.json", "{}"]]);
  assert.deepEqual(errKeys(validatePlugin(form({ entry: "app.exe", runtime: null }), exe)), []);
});

test("validatePlugin：拒绝后缀 / 不安全路径 / 体积上限 / 0 文件", () => {
  assert.deepEqual(errKeys(validatePlugin(form(), [])).includes("uploadErrNoFiles"), true);
  const lnk = [...GOOD_FILES, file("shortcut.lnk", bytesOf("x"))];
  assert.ok(errKeys(validatePlugin(form(), lnk)).includes("uploadErrExt"));
  const unsafe = [...GOOD_FILES, file("a/../b.py", bytesOf("x"))];
  assert.ok(errKeys(validatePlugin(form(), unsafe)).includes("uploadErrPathUnsafe"));
  const big: PickedFile = { path: "big.bin", size: 10 * 1024 * 1024 + 1, bytes: new Uint8Array(0) };
  assert.ok(errKeys(validatePlugin(form(), [...GOOD_FILES, big])).includes("uploadErrFileSize"));
  const b1: PickedFile = { path: "a.bin", size: 9 * 1024 * 1024, bytes: new Uint8Array(0) };
  const b2: PickedFile = { path: "b.bin", size: 9 * 1024 * 1024, bytes: new Uint8Array(0) };
  const b3: PickedFile = { path: "c.bin", size: 3 * 1024 * 1024, bytes: new Uint8Array(0) };
  assert.ok(errKeys(validatePlugin(form(), [...GOOD_FILES, b1, b2, b3])).includes("uploadErrTotalSize"));
});

test("safeRelPath：相对路径才放行", () => {
  for (const ok of ["main.py", "lib/util.py", "a/b/c.txt", "plugin.json"]) assert.equal(safeRelPath(ok), true, ok);
  for (const bad of ["", "/abs", "\\abs", "C:/x", "a\\b", "a/../b", "a/./b", "a//b", "..", "."]) {
    assert.equal(safeRelPath(bad), false, bad);
  }
});

test("pickedFromApp：base64 → 字节；空 content → 空字节（超上限不读）", () => {
  const out = pickedFromApp([
    { path: "main.py", size: 5, content: Buffer.from("print").toString("base64") },
    { path: "big.bin", size: 99999999, content: "" },
  ]);
  assert.deepEqual([...out[0].bytes], [...bytesOf("print")]);
  assert.equal(out[0].size, 5);
  assert.equal(out[1].bytes.length, 0);
  assert.equal(out[1].size, 99999999);
});

test("readManifest：AM 清单字段兜底（summary→brief、description→detail、interpreter→runtime）", () => {
  const files = filesOf([
    [
      "plugin.json",
      JSON.stringify({
        id: "AM-MD-EDITOR",
        name: "文本查看与编辑",
        version: "1.2.3",
        apiLevel: 1,
        entry: "main.py",
        interpreter: "python",
        summary: "一句话",
        description: "详细描述",
        permissions: ["read:assets", "bogus:perm"],
      }),
    ],
  ]);
  const mf = readManifest(files);
  assert.ok(mf);
  assert.equal(mf!.id, "AM-MD-EDITOR");
  assert.equal(mf!.name, "文本查看与编辑");
  assert.equal(mf!.version, "1.2.3");
  assert.equal(mf!.entry, "main.py");
  assert.equal(mf!.runtime, "python");
  assert.equal(mf!.brief, "一句话");
  assert.equal(mf!.detail, "详细描述");
  assert.deepEqual(mf!.permissions, ["read:assets", "bogus:perm"]);
  // 没有 plugin.json → null
  assert.equal(readManifest(filesOf([["main.py", "x"]])), null);
  // 坏 JSON → null（不抛）
  assert.equal(readManifest(filesOf([["plugin.json", "{bad"]])), null);
});

test("runtimeManifestFields：抄运行字段，AM 菜单 on 只认 asset / plugin（缺省 asset）", () => {
  const mf = JSON.stringify({
    interpreter: "node",
    interpreterPath: "runtime/node.exe",
    hooks: ["init", "context-menu"],
    menus: [
      { title: "打个招呼", on: "asset" },
      { title: "统计", on: "plugin" },
      { title: "没写 on", on: undefined },
      { title: "FM 旧值", on: "family" },
      { title: "", on: "asset" },
    ],
    settings: { title: "设置", hook: "settings" },
    requirements: { runtime: "Node 18+", libraries: ["a"], platforms: ["Windows", ""], note: "n" },
    summary: "小字",
    description: "长文",
    ignoredKey: "不该被抄",
  });
  const out = runtimeManifestFields(filesOf([["plugin.json", mf]]));
  assert.equal(out.interpreter, "node");
  assert.equal(out.interpreterPath, "runtime/node.exe");
  assert.deepEqual(out.hooks, ["init", "context-menu"]);
  assert.deepEqual(out.menus, [
    { title: "打个招呼", on: "asset" },
    { title: "统计", on: "plugin" },
    { title: "没写 on", on: "asset" },
  ]);
  assert.deepEqual(out.settings, { title: "设置", hook: "settings" });
  assert.deepEqual(out.requirements, {
    runtime: "Node 18+",
    libraries: ["a"],
    platforms: ["Windows"],
    note: "n",
  });
  assert.equal(out.summary, "小字");
  assert.equal(out.description, "长文");
  assert.equal("ignoredKey" in out, false);
  // 没有 plugin.json / 坏 JSON → 空对象
  assert.deepEqual(runtimeManifestFields(filesOf([["main.py", "x"]])), {});
  assert.deepEqual(runtimeManifestFields(filesOf([["plugin.json", "{bad"]])), {});
});

test("buildManifest：市场字段 + 运行字段 + files 登记（去重排序、含 plugin.json）", () => {
  const files = [
    ...GOOD_FILES,
    filesOf([
      [
        "plugin.json",
        JSON.stringify({
          hooks: ["init"],
          menus: [{ title: "查看", on: "asset" }],
          summary: "小字",
          description: "长文",
        }),
      ],
    ])[0],
  ];
  // 上面重复加了 plugin.json（一个合法一个带运行字段）：取带运行字段的那份
  const dedup = files.filter((f, i) => !(f.path === "plugin.json" && i === 0));
  const man = buildManifest(
    form({ permissions: ["read:assets", "write:plugins"], minAppVersion: "0.8.0" }),
    "alice",
    dedup,
  ) as Record<string, unknown>;
  assert.equal(man.id, "AM-DEMO-HELLO");
  assert.equal(man.name, "演示插件");
  assert.equal(man.brief, "一句话简介");
  assert.equal(man.detail, "详细说明");
  assert.equal(man.author, "alice");
  assert.equal(man.version, "1.0.0");
  assert.equal(man.entry, "main.py");
  assert.equal(man.apiLevel, 1);
  assert.deepEqual(man.permissions, ["read:assets", "write:plugins"]);
  assert.equal(man.runtime, "python");
  assert.equal(man.minAppVersion, "0.8.0");
  assert.equal(man.lang, "zh-CN");
  assert.equal(man.official, false);
  assert.match(String(man.uploadedAt), /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$/);
  assert.deepEqual(man.files, [
    { path: "lib/util.py" },
    { path: "main.py" },
    { path: "plugin.json" },
  ]);
  // 运行字段透传
  assert.deepEqual(man.hooks, ["init"]);
  assert.deepEqual(man.menus, [{ title: "查看", on: "asset" }]);
  assert.equal(man.summary, "小字");
  assert.equal(man.description, "长文");
  // minAppVersion 为空 → undefined（JSON.stringify 后该键不落盘）
  const noMin = buildManifest(form({ minAppVersion: "" }), "bob", GOOD_FILES) as Record<string, unknown>;
  assert.equal(noMin.minAppVersion, undefined);
  assert.equal("minAppVersion" in (JSON.parse(JSON.stringify(noMin)) as object), false);
});

test("createUploadGate：同一时刻只放一次，leave 后可再次进入", () => {
  const g = createUploadGate();
  assert.equal(g.enter(), true);
  assert.equal(g.enter(), false, "并发第二次进入要被挡");
  g.leave();
  assert.equal(g.enter(), true);
  g.leave();
});

test("submissions：新增 / 打补丁 / 清空已完成 / 只清自己账号的 / 删除", () => {
  resetStore();
  assert.equal(pendingCount(), 0);
  addUploads([
    { dir: "AM-A-B__alice", id: "AM-A-B", name: "甲", version: "1.0.0", prNumber: 1, prUrl: "u1" },
    { dir: "AM-C-D__bob", id: "AM-C-D", name: "乙", version: "1.0.0", prNumber: 2, prUrl: "u2" },
  ]);
  assert.equal(pendingCount(), 2);
  assert.equal(readStore().uploads.length, 2);
  assert.equal(readStore().uploads[0].state, "pending");

  patchUpload("AM-A-B__alice", { state: "merged" });
  assert.equal(pendingCount(), 1);
  patchUpload("AM-C-D__bob", { state: "closed" });
  assert.equal(pendingCount(), 0);

  // 只清 alice 的已完成：bob 的 closed 留着
  clearDoneUploads("alice");
  assert.deepEqual(readStore().uploads.map((r) => r.dir), ["AM-C-D__bob"]);

  // 同目录再提交 = 覆盖（不是并排两条）
  addUploads([{ dir: "AM-X-Y__alice", id: "AM-X-Y", name: "丙", version: "1.0.0", prNumber: 3, prUrl: "u3" }]);
  addUploads([{ dir: "AM-X-Y__alice", id: "AM-X-Y", name: "丙", version: "1.1.0", prNumber: 4, prUrl: "u4" }]);
  const mine = readStore().uploads.filter((r) => r.dir === "AM-X-Y__alice");
  assert.equal(mine.length, 1);
  assert.equal(mine[0].version, "1.1.0");
  assert.equal(mine[0].state, "pending");
  assert.equal(mine[0].prNumber, 4);

  dropUpload("AM-X-Y__alice");
  assert.equal(readStore().uploads.some((r) => r.dir === "AM-X-Y__alice"), false);
  resetStore();
  assert.equal(readStore().uploads.length, 0);
});
