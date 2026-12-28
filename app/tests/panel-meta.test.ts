import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  HIGHEST_PUBLISHED,
  TOKEN_PREFIXES,
  buildMeta,
  compareVersions,
  effectiveFloor,
  findToken,
  parseVersion,
  scanArtifacts,
  sha256Hex,
} from "../../tools/panel-meta.mjs";

/**
 * 面板发布口径（AM-0042 · T04）。三条断言对应三起真实事故（FontManager 前车之鉴）：
 *
 * 1. **meta 与 zip 对不上**：`panel-am-meta.json` 一旦靠手工编辑，迟早与 zip 漂移；
 *    根本方法是 **sha256 / size 由写出的字节现算**，函数签名里没有「传一个 sha」的口子。
 * 2. **版本不递增**：客户端只装「严格大于本机」的面板（`workshop.rs::panel_is_newer`）；
 *    用已发布过的版本号再发一次，那批机器永远收不到更新。
 * 3. **产物含令牌**：面板是公开下载的 release 资产，`ghp_…` 进 chunk 等于公开泄漏；
 *    公开的 GitHub client_id 不在黑名单里（否则每次构建假红）。
 *
 * AM 的差异（design D-10）：`HIGHEST_PUBLISHED` 随已发布版本抬高（1.0.0 于 2026-12-24 发布；
 * 1.0.1 / 1.0.2 / 1.0.3 于 2026-12-25 发布 → "1.0.3"），`current` 缺失时
 * **不 fail closed**，只用历史最高已发布版本当下限（首次发布没有基线可比）。
 */

const root = new URL("../../", import.meta.url);
const read = (p: string) => readFileSync(new URL(p, root), "utf8");

/** 一小段「像 zip」的字节：内容不重要，重要的是数字对得上 */
const ZIP = Buffer.from([0x50, 0x4b, 0x03, 0x04, 0x00, 0x11, 0x22, 0x33]);
const CURRENT = { version: "1.2.0", sha256: "old", size: 1 };

test("sha256 与 size 由字节现算，外部传进来的 sha/size 一律无效", () => {
  const out = buildMeta({ version: "1.2.1", zipBytes: ZIP, current: CURRENT });
  assert.equal(out.ok, true);
  assert.equal(out.meta.version, "1.2.1");
  assert.equal(out.meta.size, ZIP.length, "size 必须是真实字节数");
  assert.equal(out.meta.sha256, sha256Hex(ZIP), "sha256 必须与 sha256sum 同口径");

  // 同一份字节算两次必须一样（发布要可复现）
  const again = buildMeta({ version: "1.2.1", zipBytes: ZIP, current: CURRENT });
  assert.deepEqual(again.meta, out.meta);

  // 换一个字节就变
  const tweaked = Buffer.from([...ZIP.slice(0, -1), 0x34]);
  assert.notEqual(sha256Hex(tweaked), out.meta.sha256);

  // 关键：函数签名里没有「外部传 sha/size」的口子，塞进来也不生效
  const injected = buildMeta({
    version: "1.2.1",
    zipBytes: ZIP,
    current: CURRENT,
    sha256: "deadbeef",
    size: 999_999,
  });
  assert.equal(injected.meta.sha256, out.meta.sha256, "外部传 sha 必须被忽略");
  assert.equal(injected.meta.size, ZIP.length, "外部传 size 必须被忽略");

  assert.equal(
    buildMeta({ version: "1.2.1", zipBytes: Buffer.alloc(0), current: CURRENT }).reason,
    "no-bytes",
  );
});

test("版本号必须严格递增：等于基线也拒；格式只认 X.Y.Z", () => {
  const at = (version: string, current: { version: string } | null = CURRENT) =>
    buildMeta({ version, zipBytes: ZIP, current });

  // = 基线 / 小于基线 都拒
  for (const bad of ["1.2.0", "1.1.9", "1.0.0", "0.9.9"]) {
    assert.equal(at(bad).reason, "not-increasing", `${bad} 不大于 1.2.0，必须拒`);
    assert.equal(at(bad).ok, false);
  }
  assert.equal(at("1.2.1").ok, true);
  assert.equal(at("1.10.0").ok, true);

  // 格式闸门
  assert.equal(at("1.4").reason, "version-format");
  assert.equal(at("v1.2.1").reason, "version-format");
  assert.equal(at("1.2.1-beta").reason, "version-format");
  assert.equal(at("").reason, "version-format");
  assert.equal(parseVersion("1.2.3")?.major, 1);
  assert.equal(parseVersion("x"), null);

  // 比较函数本身（数字比较：1.10.0 > 1.9.9，不能按字符串比）
  assert.equal(compareVersions("1.10.0", "1.9.9"), 1);
  assert.equal(compareVersions("1.2.0", "1.2.0"), 0);
  assert.equal(compareVersions("1.1.9", "1.2.0"), -1);
  assert.equal(compareVersions("x", "1.0.0"), null);
});

test("current 缺失时只用 HIGHEST_PUBLISHED 当下限（不 fail closed；1.0.3 发布后常量=1.0.3）", () => {
  assert.equal(HIGHEST_PUBLISHED, "1.0.3");
  assert.deepEqual(effectiveFloor(null), { version: "1.0.3", side: "history" });
  assert.deepEqual(effectiveFloor({}), { version: "1.0.3", side: "history" });
  assert.deepEqual(effectiveFloor({ version: "not-a-version" }), {
    version: "1.0.3",
    side: "history",
  });

  // 已发布 1.0.3 → 下一版必须严格大于它：1.0.4 可发，1.0.3 / 1.0.2 / 1.0.1 / 1.0.0 / 0.9.9 / 0.0.0 全拒
  assert.equal(buildMeta({ version: "1.0.4", zipBytes: ZIP, current: null }).ok, true);
  assert.equal(buildMeta({ version: "1.0.4", zipBytes: ZIP }).ok, true);
  assert.equal(buildMeta({ version: "1.0.3", zipBytes: ZIP, current: null }).reason, "not-increasing");
  assert.equal(buildMeta({ version: "1.0.3", zipBytes: ZIP }).reason, "not-increasing");
  assert.equal(buildMeta({ version: "1.0.2", zipBytes: ZIP, current: null }).reason, "not-increasing");
  assert.equal(buildMeta({ version: "1.0.1", zipBytes: ZIP, current: null }).reason, "not-increasing");
  assert.equal(buildMeta({ version: "1.0.0", zipBytes: ZIP, current: null }).reason, "not-increasing");
  assert.equal(buildMeta({ version: "1.0.0", zipBytes: ZIP }).reason, "not-increasing");
  assert.equal(buildMeta({ version: "0.9.9", zipBytes: ZIP, current: null }).reason, "not-increasing");
  assert.equal(buildMeta({ version: "0.0.0", zipBytes: ZIP, current: null }).reason, "not-increasing");
  assert.equal(
    buildMeta({ version: "1.0.3", zipBytes: ZIP, current: { version: "1.0.3" } }).reason,
    "not-increasing",
  );
});

test("有效下限 = max(基线, 历史最高)；基线更旧时历史最高仍拦着", () => {
  // 基线（2.0.0）比 HIGHEST_PUBLISHED 新时以基线为准
  const ahead = { version: "2.0.0", sha256: "old", size: 1 };
  const aheadFloor = effectiveFloor(ahead);
  assert.equal(aheadFloor.version, "2.0.0");
  assert.equal(aheadFloor.side, "current");
  assert.equal(buildMeta({ version: "1.9.0", zipBytes: ZIP, current: ahead }).ok, false);
  assert.equal(buildMeta({ version: "2.0.1", zipBytes: ZIP, current: ahead }).ok, true);
  const rejected = buildMeta({ version: "1.9.0", zipBytes: ZIP, current: ahead });
  assert.equal(rejected.reason, "not-increasing");
  assert.match(rejected.detail ?? "", /2\.0\.0/);
  assert.match(rejected.detail ?? "", /--meta-in 基线/);

  // 基线旧于历史最高（这里 HIGHEST_PUBLISHED 为 1.0.3，所以用不可解析基线验证回落）
  const staleFloor = effectiveFloor({ version: "" });
  assert.equal(staleFloor.version, HIGHEST_PUBLISHED);
  assert.equal(staleFloor.side, "history");
});

test("产物命中令牌前缀被拒，且不回显疑似令牌本身", () => {
  for (const prefix of TOKEN_PREFIXES) {
    assert.equal(findToken(`前缀 ${prefix}AAAAAAAA`).prefix, prefix);
  }
  assert.equal(findToken("这里没有任何凭据"), null);
  assert.equal(findToken(""), null);
  assert.equal(findToken(undefined), null);

  const hit = findToken("const t = 'ghp_" + "0123456789abcdefghij';");
  assert.equal(hit.prefix, "ghp_");
  assert.equal(JSON.stringify(hit).includes("0123456789"), false, "只回前缀与位置，绝不回显令牌");

  const leaked = scanArtifacts([
    { name: "assets/workshop-x.js", text: "const a = 1;" },
    { name: "assets/workshop-y.js", text: "const token = '" + "github" + "_pat_AAA';" },
  ]);
  assert.equal(leaked.name, "assets/workshop-y.js");
  assert.equal(leaked.prefix, "github" + "_pat_");
  assert.equal(scanArtifacts([{ name: "a.js", text: "ok" }]), null);
  assert.equal(scanArtifacts([]), null);
});

test("黑名单只含五个 GitHub 令牌前缀（不含公开 client_id）", () => {
  assert.deepEqual(
    [...TOKEN_PREFIXES],
    ["ghp_", "github" + "_pat_", "gho_", "ghu_", "ghs_"],
    "只认这五个 GitHub 令牌前缀",
  );
  assert.equal(
    TOKEN_PREFIXES.some((p) => p.startsWith("Ov")),
    false,
    "公开的 GitHub client_id 不能进黑名单",
  );
});

test("build-workshop-panel.mjs 真的接上版本闸门 / 令牌自检 / AM 产物名", () => {
  const build = read("tools/build-workshop-panel.mjs");
  assert.match(build, /flag\("--version"\)/);
  assert.match(build, /flag\("--meta-in"\)/);
  assert.match(build, /flag\("--out"\)/);
  assert.match(build, /scanArtifacts\(/);
  assert.match(build, /buildMeta\(\{ version: versionArg, zipBytes: zip, current \}\)/);
  assert.match(build, /panel-am-meta\.json/);
  assert.match(build, /panel-am\.zip/);
  assert.match(build, /process\.exit\(1\)/);
  // 产物名不能混进 FM 的资产名
  assert.equal(/panel-fm-/.test(build), false, "AM 脚本不得产出 panel-fm-* 资产");
});

test("tools/*.mjs 不得写死本机绝对路径（含用户名）", () => {
  for (const file of [
    "tools/panel-meta.mjs",
    "tools/build-workshop-panel.mjs",
    "tools/check-panel-i18n.mjs",
  ]) {
    const src = read(file);
    assert.equal(/[A-Za-z]:[\\/]Users[\\/]/i.test(src), false, `${file} 写死了本机用户目录`);
    const userTag = "875" + "57";
    assert.equal(src.includes(userTag), false, `${file} 出现本机用户名`);
  }
});
