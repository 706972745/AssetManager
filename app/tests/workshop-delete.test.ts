import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";
import {
  deletePluginsDirect,
  dirNameOf,
  requestTakedown,
  UploadMessage,
} from "../src/workshop/upload.ts";
import {
  addTakedown,
  dropTakedown,
  patchTakedown,
  pendingCount,
  readStore,
  resetStore,
} from "../src/workshop/submissions.ts";

/**
 * 下架纯逻辑与接线单测（AM-0050 · M4 收尾，对齐 FontManager 插件中心的下架口径）。
 *
 * 钉四件事：
 * 1. **目录名归一化**（`dirNameOf`）：registry 的 `dir` 是仓库相对路径 `plugins/<id>__<作者>`，
 *    下架只该用最后一段；直接拿整条路径拼 `plugins/${dir}/` 会拼出 `plugins/plugins/…` 一条都匹配不上；
 * 2. **作者通道**：`requestTakedown` 只发一个 `[takedown]` issue（不碰 fork/PR），标题机器可读；
 * 3. **维护者直推**：`deletePluginsDirect` 逐 blob 打 `sha:null` 删除、只删目标目录、PATCH 不带 force；
 * 4. **接线**：面板走自己的确认弹层（不用会被 ACL 拦的 `window.confirm`）、按维护者身份分流、
 *    灰条/待生效标签与 9 语字典齐全、父组件先藏后确认。
 */

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "../..");
const read = (p: string) => readFileSync(resolve(root, p), "utf8");

const API = "https://api.github.com/repos/706972745/Manager-Workshop";

function jsonRes(status: number, body: unknown) {
  return {
    ok: status >= 200 && status < 300,
    status,
    text: async () => (body === undefined ? "" : JSON.stringify(body)),
  };
}

test("dirNameOf：仓库相对路径只取最后一段，裸目录名原样保留", () => {
  assert.equal(dirNameOf("plugins/AM-PACK__alice"), "AM-PACK__alice");
  assert.equal(dirNameOf("plugins/AM-FONT-RENAME__alice"), "AM-FONT-RENAME__alice");
  assert.equal(dirNameOf("plugins/my.plugin__alice"), "my.plugin__alice");
  assert.equal(dirNameOf("AM-FONT-RENAME__alice"), "AM-FONT-RENAME__alice");
  assert.equal(dirNameOf("  plugins/a__b  "), "a__b", "前后空白要容忍");
});

test("dirNameOf：越界 / 非法输入一律 null（与 Rust dir_name_of 同口径）", () => {
  for (const bad of [
    "plugins/../evil",
    "../evil",
    "plugins/./evil",
    "..",
    ".",
    "plugins\\..\\evil",
    "plugins\\evil",
    "C:/evil",
    "evil:stream",
    "plugins/.hidden",
    "plugins/",
    "",
    "   ",
    "plugins/a b",
  ]) {
    assert.equal(dirNameOf(bad), null, `应拒绝：${bad}`);
  }
});

test("两个下架入口都先用 dirNameOf 归一化，不再直接拿 dirs 拼路径", () => {
  const src = read("app/src/workshop/upload.ts");
  assert.match(src, /function removeTargets\(/, "缺少归一化入口");
  assert.match(src, /dirNameOf\(d\)/);
  const matches = src.match(/names\.some\(\(d\) => e\.path\.startsWith\(`plugins\/\$\{d\}\/`\)\)/g) ?? [];
  assert.equal(matches.length, 1, "直推那条路要按目录名匹配 blob");
  assert.match(src, /const names = removeTargets\(args\);[\s\S]{0,400}?plugins\/\$\{d\}/, "issue 通道也要用归一化后的目录名");
  assert.equal(
    /dirs\.some\(\(d\) => e\.path\.startsWith/.test(src),
    false,
    "还有一处拿原始 dirs 拼 `plugins/${dir}/` —— 会拼出 plugins/plugins/…",
  );
});

test("下架走 [takedown] issue：只发一个 issue，标题机器可读、不碰 fork / PR", async () => {
  const calls: { method: string; url: string; body: any }[] = [];
  const realFetch = globalThis.fetch;
  globalThis.fetch = (async (url: string, init: any = {}) => {
    calls.push({ method: init.method ?? "GET", url: String(url), body: init.body ? JSON.parse(init.body) : null });
    return jsonRes(201, { number: 42, html_url: "https://github.com/x/y/issues/42" });
  }) as unknown as typeof fetch;

  let out;
  try {
    out = await requestTakedown({
      token: "t",
      login: "alice",
      dirs: ["plugins/AM-PACK__alice"],
      onPhase: () => {},
      allowAny: false,
    });
  } finally {
    globalThis.fetch = realFetch;
  }

  assert.equal(out.issueNumber, 42);
  assert.equal(out.issueUrl, "https://github.com/x/y/issues/42");
  assert.equal(calls.length, 1, "下架只该有一次请求（issue）；碰 fork 就会重新掉进 404 坑");
  const req = calls[0];
  assert.equal(req.method, "POST");
  assert.equal(req.url, `${API}/issues`);
  assert.equal(req.body.title, "[takedown] plugins/AM-PACK__alice");
  assert.match(req.body.body, /@alice/);
  assert.match(req.body.body, /plugins\/AM-PACK__alice/);
  assert.match(req.body.body, /AssetManager/);
});

test("下架归属：登录名大小写不敏感；别人的目录本地就拦住；空列表拒", async () => {
  const realFetch = globalThis.fetch;
  let called = 0;
  globalThis.fetch = (async () => {
    called += 1;
    return jsonRes(201, { number: 1, html_url: "u" });
  }) as unknown as typeof fetch;
  try {
    // GitHub 登录名大小写不敏感：清单写 Alice、token 回 alice 是同一个人
    await requestTakedown({
      token: "t",
      login: "alice",
      dirs: ["plugins/AM-X-Y__Alice"],
      onPhase: () => {},
      allowAny: false,
    });
    assert.equal(called, 1, "大小写不同也是本人，应当放行");

    await assert.rejects(
      () =>
        requestTakedown({
          token: "t",
          login: "someone-else",
          dirs: ["plugins/AM-X-Y__alice"],
          onPhase: () => {},
          allowAny: false,
        }),
      (e: any) => e?.name === "UploadMessage" && e.key === "uploadErrNotOwner",
    );
    assert.equal(called, 1, "别人的目录本地就拦住，不发请求");

    // 维护者 allowAny 放行「别人的」
    await requestTakedown({
      token: "t",
      login: "maintainer",
      dirs: ["plugins/AM-X-Y__alice"],
      onPhase: () => {},
      allowAny: true,
    });
    assert.equal(called, 2);

    await assert.rejects(
      () =>
        requestTakedown({ token: "t", login: "alice", dirs: [], onPhase: () => {}, allowAny: false }),
      (e: any) => e instanceof UploadMessage && e.key === "uploadErrEmpty",
    );
    await assert.rejects(
      () =>
        requestTakedown({
          token: "t",
          login: "alice",
          dirs: ["plugins/../evil"],
          onPhase: () => {},
          allowAny: false,
        }),
      (e: any) => e instanceof UploadMessage && e.key === "uploadErrBadDir",
    );
    assert.equal(called, 2, "空列表 / 非法目录名都不发请求");
  } finally {
    globalThis.fetch = realFetch;
  }
});

test("维护者直推：只删目标目录的 blob，PATCH main 不带 force", async () => {
  const calls: { method: string; url: string; body: any }[] = [];
  const realFetch = globalThis.fetch;
  globalThis.fetch = (async (url: string, init: any = {}) => {
    const u = String(url);
    const m = init.method ?? "GET";
    const body = init.body ? JSON.parse(init.body) : null;
    calls.push({ method: m, url: u, body });
    if (u.endsWith("/git/ref/heads/main") && m === "GET") return jsonRes(200, { object: { sha: "main1" } });
    if (u.endsWith("/git/commits/main1")) return jsonRes(200, { tree: { sha: "tree0" } });
    if (u.includes("/git/trees/tree0?recursive=1")) {
      return jsonRes(200, {
        truncated: false,
        tree: [
          { path: "plugins/AM-PACK__alice/plugin.json", type: "blob" },
          { path: "plugins/AM-PACK__alice/sub/a.js", type: "blob" },
          { path: "plugins/AM-PACK__alice", type: "tree" },
          { path: "plugins/AM-OTHER__bob/plugin.json", type: "blob" },
          { path: "README.md", type: "blob" },
        ],
      });
    }
    if (u.endsWith("/git/trees") && m === "POST") return jsonRes(201, { sha: "tree1" });
    if (u.endsWith("/git/commits") && m === "POST") return jsonRes(201, { sha: "commit1" });
    if (u.endsWith("/git/refs/heads/main") && m === "PATCH") return jsonRes(200, {});
    return jsonRes(404, { message: "not mocked: " + u });
  }) as unknown as typeof fetch;

  let out;
  try {
    out = await deletePluginsDirect({
      token: "t",
      login: "alice",
      dirs: ["plugins/AM-PACK__alice"],
      onPhase: () => {},
    });
  } finally {
    globalThis.fetch = realFetch;
  }

  assert.equal(out.mode, "direct");
  const treePost = calls.find((c) => c.url.endsWith("/git/trees") && c.method === "POST");
  assert.ok(treePost, "要建新 tree");
  assert.equal(treePost!.body.base_tree, "tree0");
  assert.deepEqual(
    treePost!.body.tree.map((e: any) => e.path).sort(),
    ["plugins/AM-PACK__alice/plugin.json", "plugins/AM-PACK__alice/sub/a.js"],
    "只删目标目录下的 blob（不碰别人的插件、不碰 tree 条目）",
  );
  assert.ok(treePost!.body.tree.every((e: any) => e.sha === null && e.mode === "100644"));

  const commitPost = calls.find((c) => c.url.endsWith("/git/commits") && c.method === "POST");
  assert.match(commitPost!.body.message, /^\[remove\] AM-PACK__alice by alice/);
  assert.deepEqual(commitPost!.body.parents, ["main1"]);
  assert.equal(commitPost!.body.tree, "tree1");

  const patch = calls.find((c) => c.url.endsWith("/git/refs/heads/main") && c.method === "PATCH");
  assert.deepEqual(patch!.body, { sha: "commit1", force: false }, "绝不能带 force（不能顶掉别人的提交）");
});

test("维护者直推：目录里没有可删的 blob → uploadErrNotFound（不发 commit）", async () => {
  const realFetch = globalThis.fetch;
  let wrote = 0;
  globalThis.fetch = (async (url: string, init: any = {}) => {
    const u = String(url);
    const m = init.method ?? "GET";
    if (m !== "GET") wrote += 1;
    if (u.endsWith("/git/ref/heads/main")) return jsonRes(200, { object: { sha: "main1" } });
    if (u.endsWith("/git/commits/main1")) return jsonRes(200, { tree: { sha: "tree0" } });
    if (u.includes("/git/trees/tree0?recursive=1")) {
      return jsonRes(200, { truncated: false, tree: [{ path: "plugins/AM-OTHER__bob/plugin.json", type: "blob" }] });
    }
    return jsonRes(404, { message: "unexpected" });
  }) as unknown as typeof fetch;
  try {
    await assert.rejects(
      () =>
        deletePluginsDirect({
          token: "t",
          login: "alice",
          dirs: ["plugins/AM-PACK__alice"],
          onPhase: () => {},
        }),
      (e: any) => e instanceof UploadMessage && e.key === "uploadErrNotFound",
    );
    assert.equal(wrote, 0, "找不到目录就停，不写任何东西");
  } finally {
    globalThis.fetch = realFetch;
  }
});

test("面板交接线：自己的确认弹层（不用 window.confirm）、按维护者分流、灰条与持久记录", () => {
  const dialog = read("app/src/workshop/UploadDialog.tsx");

  // ① 不能用 window.confirm（插件中心窗口没有 dialog ACL，会白屏）
  assert.equal(/window\.confirm\(/.test(dialog), false, "不能用 window.confirm");
  assert.match(dialog, /role="alertdialog"/);
  assert.match(dialog, /ws-ask-mask/);

  // ② 面板交给下架的目录来自 communityDirFor（末段），不是 registry 的整条路径
  assert.match(dialog, /communityDirFor\(e\)/);
  assert.equal(/dir: e\.dir!/.test(dialog), false, "不能把 registry 的 dir 原样传给下架");

  // ③ 非维护者不再先撞直推：直接开 [takedown] issue
  const at = dialog.indexOf("const removeOne");
  assert.ok(at > 0, "找不到 removeOne");
  const body = dialog.slice(at, dialog.indexOf("const takedownOf", at));
  assert.match(body, /if \(isMaintainer\)/, "直推必须先按维护者身份分流");
  assert.match(body, /\[403, 404, 409, 422\]/, "直推被拒（含 404）要退回 issue 通道");
  assert.match(body, /requestTakedown\(/, "普通作者走 issue 通道");
  assert.match(body, /uploadDeleteSubmitted/, "普通作者要看到「已提交下架请求 #N」");
  assert.equal(/deletePlugins\(/.test(body), false, "不能走 fork+PR 下架");

  // ④ 已下架的行保留为待生效灰条，且清单重算后自动摘掉标记
  assert.equal(
    /if \(!dir \|\| deleted\.includes\(dir\)\) continue/.test(dialog),
    false,
    "不能在下架后立刻把条目过滤掉",
  );
  assert.match(dialog, /pending: deleted\.includes\(dir\) \|\| removedIds\.includes\(e\.id\)/);
  assert.match(dialog, /ws-up-tag-pending/);
  assert.match(dialog, /uploadDeletePendingTag/);
  assert.match(dialog, /const kept = deleted\.filter\(\(d\) => present\.has\(d\)\)/);
  assert.match(dialog, /if \(kept\.length !== deleted\.length\) setDeleted\(kept\)/);

  // ⑤ 父组件：下架成功先本地藏 + 宽限期到点用 API 复核才放回
  const app = read("app/src/workshop/App.tsx");
  assert.match(app, /const liveEntries = useMemo/);
  assert.match(app, /removed\[e\.id\] === undefined/);
  assert.match(app, /stillInRepo\(stillThere, dirOf\)/);
  assert.match(app, /dropTakedown\(dir\)/);
  assert.match(app, /removedIds=\{Object\.keys\(removed\)\}/);
  assert.match(app, /onRemoved=\{markRemoved\}/);
  assert.match(app, /onChanged=\{onSubsChanged\}/);
  assert.match(app, /t\("takedownFailed"\)/);
});

test("9 语字典都有下架相关键（值不许回退成 key）", () => {
  const i18n = read("app/src/workshop/i18n.ts");
  for (const key of [
    "uploadMineTitle",
    "uploadMineHint",
    "uploadDelete",
    "uploadDeleting",
    "uploadDeleteConfirm",
    "uploadDeleteSubmitted",
    "uploadDeletePendingTag",
    "uploadDeleteDoneTag",
    "uploadDeleteDone",
    "uploadRecRemove",
    "takedownFailed",
    "uploadOwnerTag",
    "uploadErrNotOwner",
    "uploadErrNotFound",
    "uploadErrBadDir",
    "uploadErrTreeTooBig",
  ]) {
    const n = (i18n.match(new RegExp(`"${key}"\\s*:`, "g")) ?? []).length;
    assert.equal(n, 9, `九套语言各一条 ${key}（实际 ${n}）`);
  }
});

test("submissions：下架记录的新增 / 打补丁 / 删除 / 计入 pendingCount", () => {
  resetStore();
  assert.equal(pendingCount(), 0);

  addTakedown({ dir: "AM-PACK__alice", id: "AM-PACK", name: "甲", mode: "issue", issueNumber: 7 });
  assert.equal(pendingCount(), 1);
  assert.equal(readStore().takedowns.length, 1);
  assert.equal(readStore().takedowns[0].mode, "issue");
  assert.equal(readStore().takedowns[0].issueNumber, 7);
  assert.equal(typeof readStore().takedowns[0].at, "number");

  // 同目录再提交 = 覆盖
  addTakedown({ dir: "AM-PACK__alice", id: "AM-PACK", name: "甲", mode: "direct", goneAt: 123 });
  assert.equal(readStore().takedowns.length, 1);
  assert.equal(readStore().takedowns[0].mode, "direct");

  patchTakedown("AM-PACK__alice", { hidden: true });
  assert.equal(readStore().takedowns[0].hidden, true);
  patchTakedown("不存在__x", { hidden: true });
  assert.equal(readStore().takedowns.length, 1, "不存在的目录不新增");

  dropTakedown("AM-PACK__alice");
  assert.equal(readStore().takedowns.length, 0);
  assert.equal(pendingCount(), 0);
  resetStore();
});
