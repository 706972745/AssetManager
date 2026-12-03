# ADR-0011 与 FontManager 硬边界：共用工具链，不共用代码

- **状态**：active（边界规则全部有效；其中「工具链寄宿在 FontManager 下」的**位置描述**已 superseded → 见文末修订 R1）
- **决策人**：需求 owner（归档 §0 记录为「重中之重」）
- **决策时间**：历史决策（归档 `WORKLOG.md` §0）
- **依据来源**：`docs/archive/WORKLOG.md` §0 B1–B5
- **影响面**：代码、配置、数据目录、端口、单实例、发版线

## 背景

同一作者的两个 Windows 桌面软件（FontManager 与 AssetManager），视觉语言刻意一致（一家人），工程上必须像两个软件。工具链（Rust + 便携 MSVC + Windows SDK）体积大、装起来麻烦，两个项目共用一份放在 FontManager 目录下。

## 决策

五条硬边界，破一条即技术债：

| # | 边界 | 含义 |
|---|---|---|
| B1 | 代码不共享 | 不 import、不 `path = "../FontManager/..."` 之类的跨项目依赖、不复制整模块。样式/控件是**照数值重写**的独立副本，注释标来源只供对照 |
| B2 | 配置不共享 | 独立 identifier、独立数据目录、独立 dev 端口、独立单实例锁。绝不读写对方的 `state.json` / `api.json` / `plugins/` / `data/` |
| B3 | 不并成插件/子程序 | 不是对方的插件、不是其一个页面 |
| B4 | 仓库/发版线独立 | 自己的 remote、tag、CI（若有）、安装包命名。令牌可共用，但只做认证，绝不进版本库 |
| B5 | 文档/账本各自一份 | 决策不混在同一份记录里 |

**唯一共用**：便携工具链（外部绝对路径 `env.sh`）与视觉语言。

## 后果

**正面**
- 两个项目可独立演进、独立回滚、独立发版。
- 不会出现「改 FontManager 的 UI 把 AssetManager 带崩」。

**负面**
- 重复代码（样式/控件）。这是**刻意的重复**，用注释标来源而不是抽公共库。
- 工具链外置意味着对方目录变了，本项目的构建就断（已真实发生过：FontManager 曾从 `软件迭代/` 搬到 `软件/`，旧路径直接报 `No such file or directory`；后又整体搬到 `Manager 项目/toolchain/`，见文末修订 R1）。**位置类事实会反复过期，所以这里只记录"会发生什么"，不记录"现在在哪"。**

## 反悔代价

**高**：数据混在一起是已经付过代价的事故形态。

## 验证方式

- （A）`grep -rn "FontManager" app/src core/src src-tauri/src` 只应出现在注释/文档，不得有 import 或路径依赖。
- （A）`grep -n "identifier" src-tauri/tauri.conf.json` 独立；端口、数据目录、单实例名各自独立。
- （B）同时运行两个软件，互不影响。
- （C）任何「顺手复用」提案：架构 owner 裁决。

---

## 修订记录（只追加，不改写上面的原始决策）

### R1 · 2026-12-01：工具链宿主变更，「共用」的**位置**变了，**边界**没变

原文里的「唯一共用：便携工具链（外部绝对路径 `env.sh`）与视觉语言」中，**位置部分已失效**：

| 项 | 原文（历史） | 现状（实测 2026-12-01） |
|---|---|---|
| 工具链位置 | `…/wordbuddy/软件/FontManager/Fonts工程文件/env.sh` | `…/wordbuddy/Manager 项目/toolchain/env.sh`（3197 字节，同级 `env/`、`vs2022/`） |
| 旧路径状态 | 可用 | **不存在**（`ls` 报 No such file or directory） |
| 宿主关系 | 寄宿在 FontManager 目录下 | `toolchain/` 与 `AssetManager/`、`FontManager/`、`FontManager-plugin/` 同为 `Manager 项目/` 下的**兄弟目录** |
| 是否仍共用 | 是 | **是**（`env.sh` 自述「两项目共用」；且是**只读**环境，装坏两个一起坏） |

**结论**：B1–B5 五条边界规则**全部仍然有效**（代码/配置/仓库/发版线依旧不共享）。
变的只是「共用的那个基础设施放在哪」——而这正是原文里最容易过期、也最容易被当成依赖的一段。

**配套更新**：`invariants.md` INV-08/INV-09、`agent-rules/build-and-toolchain.md` B-01/B-13 已按实测改。
旧文档 `导游/项目事实.md` §3 关于「工具链在 FontManager 里、搬走会同时破坏两边」的论述 → **superseded**（方向说对了：搬走确实会断；但它没说搬完之后该怎么读）。

