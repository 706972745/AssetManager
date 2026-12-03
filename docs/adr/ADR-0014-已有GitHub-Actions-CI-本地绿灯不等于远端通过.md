# ADR-0014 已有 GitHub Actions CI：本地绿灯不等于远端通过

- **状态**：active
- **决策人**：现状事实（2026-12-01 实测）；是否把 CI 作为**放行条件**仍待 owner 裁决
- **决策时间**：2026-12-01
- **依据来源**：`.github/workflows/ci.yml` 实测（3834 字节，2026-11-24 更新）；手册 §10.1（五段信任）、§10.2（manual_local 能承诺什么）、§1.4（三档）；旧记录「附录 D 差异 D5：无 CI 校验」
- **影响面**：证据形式、发版流程、`.agent/policy/meta.md` 的能力声明、`controls.md` 清单

## 背景

旧材料（含归档的 `WORKLOG.md` 第 33.4 节附录 D 差异 D5、旧 `AGENTS.md`、`docs/AssetManager-团队协作规范与交付流程.md`）多处写「**本项目无 CI 校验**」，并以此为前提设计了不少人工核对流程。

**这个前提是错的。** 实测：仓库根有 `.github/workflows/ci.yml`，3834 字节，2026-11-24 更新，内容完整：

| 项 | 实测内容 |
|---|---|
| 触发 | push 到 `main`、打 `v*` tag、`pull_request`、`workflow_dispatch` |
| 并发 | 有 `concurrency` 分组，`cancel-in-progress: true` |
| 权限 | 顶层 `permissions: contents: read`；只有 `release` job 拿 write |
| 凭据 | checkout 一律 `persist-credentials: false`（`GITHUB_TOKEN` 不进 `.git/config`） |
| `build` job | `windows-latest`：`actions/setup-node` + `npm ci` → 前端类型检查与构建 → `cargo test --release`（core）→ `cargo test --release`（`src-tauri`，覆盖更新器单测）→ `tauri build`（显式清空 `beforeBuildCommand`，避免重复构建前端）→ 上传 NSIS 安装包 artifact |
| `release` job | 仅 tag 时：下载 artifact，用官方 Release API（`softprops/action-gh-release`）挂资产 |
| 供应链 | 所有第三方 action **钉 commit SHA**（注释保留版本号） |

另有旁证：坑表里「tag 推上去 CI release job success，但 `/releases/tags/vX` 返回 404」这条（`pitfalls.md` A 域 #106）**只能在真实 CI 运行中被发现** —— 进一步说明它确实跑过。

## 决策

1. **承认 CI 存在且是有效设施**，「无 CI 校验」的旧口径**作废**（旧条目标 superseded，不再作为设计前提）。
2. **本地绿灯不得绕过远端 CI**：手册 §10.2 —— 已有平台必需 CI 时，普通本地绿灯不能替代服务端条件。要用替代控制，必须是「治理预定义、服务端可审计、有权 owner 批准」，并**记为替代控制**，不记为「CI pass」。
3. **但不得因此假定门禁存在**：本机**无法核实** ① 最近是否成功运行、② 分支保护 / required checks 是否开启、③ CI 是否被任何流程当作放行条件。这三项**全部**记 `unknown`，不进 `verification_limit` 以外的任何地方。
4. **引用 CI 结果的最小要求**：`run.head_sha` = 被交付的 commit；给得出 run 链接与时间；给不出就写 `unknown`，**不许写「CI 通过」**。
5. **CI 存在 ≠ 证据可信**：手册 §10.1 五段信任 —— 受保护 workflow 不等于 runner、缓存、报告、产物可信。本项目未对这些做任何核实。
6. 是否把 CI 设为**放行条件**、是否启分支保护：**待 owner 裁决**（见 `pre-risk-AM-0001.md` 待明确事项）。

## 后果

**正面**
- 不会再有「本地验完就发版，远端其实红的」这类事故；
- 也不会因为「有 CI」就假装有受保护门禁，导致直接改主干无人拦。

**负面 / 需要接受的摩擦**
- 每次交付都要多一步「核 run 的 SHA」，而本机 `gh` 是否可用、网络是否通都未验证 → 实际操作中可能频繁落到 `unknown`。
- 本地与远端两套命令可能不一致（远端用 `cargo test --release` + `tauri build`，本地可能只跑 core 单测），**不一致本身就是风险**，记录时必须写清「跑的是哪一套」。

## 反悔代价

**低**：把「不得假定保护已开」改成「已确认保护开启」只需要一次核实（看仓库 Settings → Branches 的实际截图或 API 结果），不需要改架构。
但**必须真的核实过**才能改，不能因为「一般来说 GitHub 都能开」就改。

## 验证方式

- （A）`wc -c .github/workflows/ci.yml` 与 `grep -c "uses:" .github/workflows/ci.yml`：只证明文件形态，不证明运行。
- （B）`gh run list --limit 5`（或网页 Actions 页），核 `head_sha` 与交付 commit；记录结论 + 链接 + 时间。**本次迁移未执行**（`not_run`）。
- （C）分支保护是否开启：须由 owner 或拥有仓库管理权限的人实际查看并留证；本机无法核实。
- 一致性检查：`.agent/policy/meta.md` 的 `actual_protection_capability` 必须**分本地/远端两层**写，且与本 ADR 一致。
