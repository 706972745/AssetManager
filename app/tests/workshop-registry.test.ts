import test from "node:test";
import assert from "node:assert/strict";
import {
  MEETS_MIN_APP,
  PLUGIN_ID_MAX,
  PLUGIN_ID_RE,
  applyWorkshopFilters,
  communityDirFor,
  compareVersions,
  hasUpdate,
  humanBytes,
  isPluginId,
  isSafeDirName,
  matchesWorkshopQuery,
  meetsMinAppVersion,
  parseWorkshopIndex,
  parseWorkshopIndexStrict,
  percentOf,
  workshopAuthorLabel,
} from "../src/workshop/registry.ts";
import type { WorkshopEntry } from "../src/workshop/registry.ts";

/**
 * 面板纯逻辑单测（AM-0042 · T05，AC-42-28 / 25）。
 * 覆盖：parseWorkshopIndex 宽容解析（永不抛）、AM- 前缀过滤（`FM-X-Y` 被丢）、
 * 筛选/搜索、hasUpdate / compareVersions / communityDirFor / humanBytes /
 * percentOf（0–100 夹逼）。
 */

function entry(over: Partial<WorkshopEntry> = {}): WorkshopEntry {
  return {
    id: "AM-DEMO-HELLO",
    name: "演示插件",
    brief: "一句话介绍",
    detail: "详细说明全文",
    author: "alice",
    official: false,
    version: "1.2.0",
    runtime: null,
    minAppVersion: null,
    lang: "zh-CN",
    download: null,
    size: 2048,
    dir: "AM-DEMO-HELLO__alice",
    files: [{ path: "main.py", sha256: "aa", url: "https://x/main.py", size: 64 }],
    permissions: ["read:assets"],
    ...over,
  };
}

// ── 解析：宽容、永不抛、AM- 前缀过滤 ────────────────────────────────────

test("parseWorkshopIndex merges official + community and marks official", () => {
  const doc = {
    version: 1,
    generatedAt: "2026-12-23T10:00:00Z",
    official: [{ id: "AM-MD-EDITOR", name: "文本查看与编辑", author: "official" }],
    plugins: [entry()],
  };
  const idx = parseWorkshopIndex(doc);
  assert.equal(idx.entries.length, 2);
  assert.equal(idx.entries[0].id, "AM-MD-EDITOR");
  assert.equal(idx.entries[0].official, true, "官方区条目无条件盖 official 章");
  assert.equal(idx.entries[1].official, false);
  assert.equal(idx.version, "1");
  assert.equal(idx.generatedAt, "2026-12-23T10:00:00Z");
});

test("parseWorkshopIndex 只认 AM- 前缀：FM- 条目在解析阶段直接丢", () => {
  const idx = parseWorkshopIndex({
    official: [{ id: "FM-FONT-SYNC", name: "字体同步" }],
    plugins: [
      entry({ id: "FM-FONT-RENAME" }),
      entry({ id: "AM-DEMO-HELLO" }),
      entry({ id: "am-lower-case" }),
      entry({ id: "AM-ONLYONE" }),
      entry({ id: "AM-A-B-C" }),
    ],
  });
  assert.deepEqual(
    idx.entries.map((e) => e.id),
    ["AM-DEMO-HELLO"],
  );
  // 正则与上限口径
  assert.equal(PLUGIN_ID_RE.test("AM-A-1"), true);
  assert.equal(PLUGIN_ID_MAX, 40);
  assert.equal(isPluginId("AM-DEMO-HELLO"), true);
  assert.equal(isPluginId("  AM-DEMO-HELLO  "), true);
  assert.equal(isPluginId("FM-DEMO-HELLO"), false);
  assert.equal(isPluginId("am-demo-hello"), false);
  assert.equal(isPluginId("AM-ONLYONE"), false);
  assert.equal(isPluginId("AM-A-B-C"), false, "只认 AM- 后两段");
  assert.equal(isPluginId(""), false);
  assert.equal(isPluginId(`AM-${"A".repeat(40)}-B`), false, "超过 40 字符的 id 必须丢");
});

test("parseWorkshopIndex is tolerant: missing fields get defaults", () => {
  const idx = parseWorkshopIndex({ plugins: [{ id: "AM-A-1" }] });
  const e = idx.entries[0];
  assert.equal(e.name, "AM-A-1"); // 名字回落到 id
  assert.equal(e.brief, "");
  assert.equal(e.detail, "");
  assert.equal(e.author, "");
  assert.equal(e.runtime, null);
  assert.equal(e.minAppVersion, null);
  assert.equal(e.lang, null);
  assert.equal(e.download, null);
  assert.equal(e.size, 0);
  assert.equal(e.dir, null);
  assert.deepEqual(e.permissions, []);
  assert.equal(e.files, null);
  assert.equal(e.version, "");
});

test("parseWorkshopIndex drops entries without id / non-objects", () => {
  const idx = parseWorkshopIndex({
    plugins: [{ name: "no id" }, "junk", 42, null, { id: "AM-OK-1" }],
  });
  assert.equal(idx.entries.length, 1);
  assert.equal(idx.entries[0].id, "AM-OK-1");
});

test("parseWorkshopIndex never throws on garbage input", () => {
  for (const garbage of [null, undefined, 42, "text", [], { official: "x", plugins: 7 }]) {
    const idx = parseWorkshopIndex(garbage);
    assert.deepEqual(idx.entries, []);
    assert.equal(idx.version, null);
    assert.equal(idx.generatedAt, null);
  }
});

test("parseWorkshopIndex filters file rows missing path/url instead of dropping the entry", () => {
  const idx = parseWorkshopIndex({
    plugins: [
      {
        id: "AM-A-1",
        files: [{ path: "p", url: "u" }, { path: "no-url" }, { url: "no-path" }, "junk"],
      },
    ],
  });
  assert.equal(idx.entries[0].files!.length, 1);
  assert.equal(idx.entries[0].files![0].path, "p");
  assert.equal(idx.entries[0].files![0].sha256, "");
  assert.equal(idx.entries[0].files![0].size, 0);
});

test("parseWorkshopIndex handles numeric / string size and non-string permissions", () => {
  const idx = parseWorkshopIndex({
    plugins: [
      {
        id: "AM-A-1",
        size: "4096",
        permissions: ["read:assets", 7, null, "write:curation"],
        runtime: "python",
      },
    ],
  });
  assert.equal(idx.entries[0].size, 4096);
  assert.deepEqual(idx.entries[0].permissions, ["read:assets", "write:curation"]);
  assert.equal(idx.entries[0].runtime, "python");
});

test("parseWorkshopIndexStrict throws on invalid JSON / empty list", () => {
  assert.throws(() => parseWorkshopIndexStrict("not json"));
  assert.throws(() => parseWorkshopIndexStrict("{}"));
  assert.throws(() => parseWorkshopIndexStrict('{"plugins":[{"id":"FM-X-Y"}]}'));
  const ok = parseWorkshopIndexStrict(
    JSON.stringify({ plugins: [entry({ id: "AM-DEMO-HELLO" })] }),
  );
  assert.equal(ok.entries.length, 1);
});

// ── 搜索 / 筛选 ─────────────────────────────────────────────────────────

test("matchesWorkshopQuery hits name, brief and author case-insensitively", () => {
  const e = entry({ name: "Markdown Editor", brief: "Batch edit text", author: "Alice" });
  assert.equal(matchesWorkshopQuery(e, "markdown"), true);
  assert.equal(matchesWorkshopQuery(e, "EDIT"), true);
  assert.equal(matchesWorkshopQuery(e, "ALICE"), true);
  assert.equal(matchesWorkshopQuery(e, "nomatch"), false);
  assert.equal(matchesWorkshopQuery(e, ""), true);
  assert.equal(matchesWorkshopQuery(e, "   "), true);
});

test("applyWorkshopFilters: kind / status / runtimeOnly / query 组合", () => {
  const entries = [
    entry({ id: "AM-OFF-PY", official: true, runtime: "python", version: "1.4.0" }),
    entry({ id: "AM-COM-PY", official: false, runtime: "python", version: "1.0.0" }),
    entry({ id: "AM-COM-NODE", official: false, runtime: "node", version: "1.0.0", name: "Node tool" }),
    entry({ id: "AM-COM-NONE", official: false, runtime: null, version: "1.0.0" }),
  ];
  const installedIds = new Set(["AM-OFF-PY", "AM-COM-PY", "AM-COM-NODE"]);
  const installedVersions = new Map([
    ["AM-OFF-PY", "1.3.0"], // 远端 1.4.0 > 本机 1.3.0 → 可更新
    ["AM-COM-PY", "1.0.0"], // 相同 → 不可更新
    ["AM-COM-NODE", "1.2.0"], // 本机更新 → 不可更新（不降级）
  ]);
  const base = { query: "", installedIds, installedVersions };

  assert.deepEqual(
    applyWorkshopFilters(entries, { ...base, kind: "official", status: "all", runtimeOnly: false }).map((e) => e.id),
    ["AM-OFF-PY"],
  );
  assert.deepEqual(
    applyWorkshopFilters(entries, { ...base, kind: "community", status: "all", runtimeOnly: false }).map((e) => e.id),
    ["AM-COM-PY", "AM-COM-NODE", "AM-COM-NONE"],
  );
  assert.deepEqual(
    applyWorkshopFilters(entries, { ...base, kind: "all", status: "installed", runtimeOnly: false }).map((e) => e.id),
    ["AM-OFF-PY", "AM-COM-PY", "AM-COM-NODE"],
  );
  assert.deepEqual(
    applyWorkshopFilters(entries, { ...base, kind: "all", status: "updatable", runtimeOnly: false }).map((e) => e.id),
    ["AM-OFF-PY"],
  );
  assert.deepEqual(
    applyWorkshopFilters(entries, { ...base, kind: "all", status: "all", runtimeOnly: true }).map((e) => e.id),
    ["AM-OFF-PY", "AM-COM-PY", "AM-COM-NODE"],
  );
  assert.deepEqual(
    applyWorkshopFilters(entries, {
      ...base,
      query: "node",
      kind: "all",
      status: "all",
      runtimeOnly: false,
    }).map((e) => e.id),
    ["AM-COM-NODE"],
  );
  // installedVersions 缺省时不崩（updatable 判定为不可更新）
  assert.deepEqual(
    applyWorkshopFilters(entries, {
      query: "",
      installedIds,
      kind: "all",
      status: "updatable",
      runtimeOnly: false,
    }),
    [],
  );
});

// ── 展示辅助 ────────────────────────────────────────────────────────────

test("humanBytes formats B/KB/MB and treats 0 as unknown", () => {
  assert.equal(humanBytes(0), null);
  assert.equal(humanBytes(-5), null);
  assert.equal(humanBytes(Number.NaN), null);
  assert.equal(humanBytes(512), "512 B");
  assert.equal(humanBytes(2048), "2.0 KB");
  assert.equal(humanBytes(5.5 * 1024 * 1024), "5.5 MB");
  assert.equal(humanBytes(3 * 1024 * 1024 * 1024), "3.0 GB");
});

test("workshopAuthorLabel: official empty, missing author falls back to anonymous", () => {
  assert.equal(workshopAuthorLabel(entry({ official: true })), "");
  assert.equal(workshopAuthorLabel(entry({ author: "alice" })), "alice");
  assert.equal(workshopAuthorLabel(entry({ author: "" })), "anonymous");
});

test("isSafeDirName / communityDirFor: 合法目录名通过，越界一律 null（不静默纠正）", () => {
  assert.equal(isSafeDirName("AM-DEMO-HELLO__alice"), true);
  assert.equal(isSafeDirName("my.plugin__alice"), true);
  assert.equal(isSafeDirName(""), false);
  assert.equal(isSafeDirName(".hidden"), false);
  assert.equal(isSafeDirName("a b"), false);
  assert.equal(isSafeDirName("a/b"), false);
  assert.equal(isSafeDirName("a\\b"), false);
  assert.equal(isSafeDirName("a:b"), false);
  assert.equal(isSafeDirName("x".repeat(121)), false);

  assert.equal(communityDirFor(entry({ dir: "dir-from-registry" })), "dir-from-registry");
  assert.equal(communityDirFor(entry({ dir: null })), "AM-DEMO-HELLO__alice");
  assert.equal(communityDirFor(entry({ dir: null, author: "" })), "AM-DEMO-HELLO__anonymous");
  // registry 的 dir 是仓库相对路径，只取最后一段
  assert.equal(
    communityDirFor(entry({ dir: "plugins/AM-DEMO-HELLO__alice" })),
    "AM-DEMO-HELLO__alice",
  );
  assert.equal(communityDirFor(entry({ dir: "plugins/my.plugin__alice" })), "my.plugin__alice");
  // 越界：绝对不纠正成最后一段
  assert.equal(communityDirFor(entry({ dir: "plugins/../evil" })), null);
  assert.equal(communityDirFor(entry({ dir: "../evil" })), null);
  assert.equal(communityDirFor(entry({ dir: "plugins/./evil" })), null);
  assert.equal(communityDirFor(entry({ dir: "plugins\\..\\evil" })), null);
  assert.equal(communityDirFor(entry({ dir: "C:/evil" })), null);
  assert.equal(communityDirFor(entry({ dir: "evil:stream" })), null);
  assert.equal(communityDirFor(entry({ dir: "plugins/.hidden" })), null);
  assert.equal(communityDirFor(entry({ dir: "plugins/" })), null);
  assert.equal(communityDirFor(entry({ dir: "plugins/a b" })), null);
  // 空 / 纯空白 dir → 回落 <id>__<author>
  assert.equal(communityDirFor(entry({ dir: "" })), "AM-DEMO-HELLO__alice");
  assert.equal(communityDirFor(entry({ dir: "   " })), "AM-DEMO-HELLO__alice");
});

// ── 版本比较 / 更新判定 ─────────────────────────────────────────────────

test("compareVersions compares numerically per segment", () => {
  assert.equal(compareVersions("2.1.7", "2.1.7"), 0);
  assert.ok(compareVersions("2.2.0", "2.1.9") > 0);
  assert.ok(compareVersions("2.1.6", "2.1.10") < 0); // 不是字符串比较
  assert.ok(compareVersions("2.10.0", "2.9.0") > 0);
  assert.equal(compareVersions("2.1", "2.1.0"), 0); // 缺段按 0
});

test("hasUpdate: 远端更大才更新；v 前缀可认；任一侧缺 → false", () => {
  assert.equal(hasUpdate("1.2.0", "1.1.0"), true);
  assert.equal(hasUpdate("v1.2.0", "1.1.0"), true);
  assert.equal(hasUpdate("1.2.0", "v1.2.0"), false, "相等不更新");
  assert.equal(hasUpdate("1.0.0", "1.2.0"), false, "本机更新不降级");
  assert.equal(hasUpdate("1.2.0", null), false, "本机没装不算更新");
  assert.equal(hasUpdate(null, "1.0.0"), false, "清单没写版本判不了");
  assert.equal(hasUpdate("", "1.0.0"), false);
  assert.equal(hasUpdate("1.10.0", "1.9.9"), true, "数字比较而非字符串");
});

test("meetsMinAppVersion: null min means no restriction; MEETS_MIN_APP 开关存在", () => {
  assert.equal(MEETS_MIN_APP, true);
  assert.equal(meetsMinAppVersion("0.8.3", null), true);
  assert.equal(meetsMinAppVersion("0.8.3", "0.8.3"), true);
  assert.equal(meetsMinAppVersion("0.8.2", "0.8.3"), false);
  assert.equal(meetsMinAppVersion("0.9.0", "0.8.3"), true);
});

test("percentOf: 0–100 整数，total<=0 / 非有限 → 0，越界夹逼", () => {
  assert.equal(percentOf(0, 100), 0);
  assert.equal(percentOf(50, 100), 50);
  assert.equal(percentOf(1, 3), 33);
  assert.equal(percentOf(2, 3), 67);
  assert.equal(percentOf(100, 100), 100);
  assert.equal(percentOf(150, 100), 100, "超过 100 必须夹到 100");
  assert.equal(percentOf(-5, 100), 0, "负数夹到 0");
  assert.equal(percentOf(10, 0), 0, "total 未知 → 0（面板显示不确定态）");
  assert.equal(percentOf(10, -1), 0);
  assert.equal(percentOf(Number.NaN, 100), 0);
  assert.equal(percentOf(10, Number.NaN), 0);
});
