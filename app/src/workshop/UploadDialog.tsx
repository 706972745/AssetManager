/**
 * 上传弹窗（AM-0048 · M4 + AM-0050 下架，照 FontManager 插件中心 UploadDialog 同口径移植）：
 * 连账号 → 选目录 / 选 zip（**可多选**）→ 逐个确认清单 → 勾规则 → 一次提交（一个 PR）。
 *
 * 多个插件共用一次提交、一个 PR：它们本来就是同一批东西，让维护者点 5 次合并
 * 是给自己找事。每个目录各有一份 plugin.json，有清单就自动预填，没有就点开手填。
 *
 * AM-0050 补上下架（M4 遗留）：「我上传过的插件」按署名列出自己的社区件，可下架
 * （维护者直推 main；普通作者开 `[takedown]` issue，由 registry 的 takedown.yml 校验后直删）；
 * 已提交的条目压灰挂「待生效 / 已下架」，关掉弹窗再开仍在（localStorage 持久记录）。
 *
 * 与 FontManager 版的差异（写在这里，别当成漏了）：
 * - 输入框用原生 `<input class="ws-input">`（AM 面板没有自绘光标的 primitives）；
 * - 确认弹层用普通 `div` + CSS 动效（AM 面板没引 motion）；
 * - 文案里没有「匿名署名」一说（AM 只认 GitHub 登录名）。
 */
import {
  AlertTriangle,
  Check,
  Copy,
  ExternalLink,
  FileArchive,
  FolderOpen,
  LoaderCircle,
  LogIn,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { holdBlurGuard, panelApi, probePluginDir } from "./api.ts";
import { useGithubAuth } from "./auth.ts";
import {
  canMaintain,
  createUploadGate,
  deletePluginsDirect,
  DENIED_EXTS,
  DANGEROUS_PERMS,
  ForkBehindError,
  forkHeadSha,
  GhError,
  MAX_NAME,
  PERMS,
  pickedFromApp,
  pullStatus,
  readManifest,
  requestTakedown,
  uploadPlugins,
  UploadConflictError,
  UploadMessage,
  validatePlugin,
  type PickedFile,
  type PluginForm,
  type UploadGate,
  type UploadItem,
  type UploadPhase,
} from "./upload.ts";
import {
  addTakedown,
  addUploads,
  clearDoneUploads,
  dropTakedown,
  dropUpload,
  patchTakedown,
  patchUpload,
  readStore,
  type SubmissionStore,
} from "./submissions.ts";
import { communityDirFor, type WorkshopEntry } from "./registry.ts";

type TFn = (key: string, vars?: Record<string, string | number>) => string;

const EMPTY_FORM: PluginForm = {
  id: "",
  name: "",
  entry: "",
  version: "1.0.0",
  apiLevel: 1,
  permissions: [],
  brief: "",
  detail: "",
  runtime: null,
  lang: "zh-CN",
  minAppVersion: "",
};

/**
 * fork 同步的等待节奏：3 秒问一次，最多 40 次（2 分钟）。
 *
 * 这一步发生在**浏览器里**（GitHub 自己的 Sync fork），软件只能在旁边看。
 * 2 分钟是"去点一下再切回来"的合理上限；超时就停止轮询（省请求），但引导条留着，
 * 用户随时可以再点上传。
 */
const FORK_SYNC_POLL_MS = 3_000;
const FORK_SYNC_MAX_POLLS = 40;

/** 目录里没有 plugin.json 时，靠后缀猜一个入口（只有一个候选才敢猜） */
function guessEntry(files: PickedFile[]): string {
  const cands = files.filter((f) => /\.(py|js|mjs|cjs)$/i.test(f.path));
  return cands.length === 1 ? cands[0].path : "";
}

interface Draft {
  key: string;
  dirName: string;
  files: PickedFile[];
  form: PluginForm;
  hasManifest: boolean;
  /**
   * 已经提交过的草稿。
   *
   * 提交成功后不把草稿丢掉、也不让表单继续挂着旧内容：这一行改成「已提交 #N」，
   * 不能再编辑、也**不可能再提交一次**（否则一点又开一个重复 PR）。
   * 表单空出来，用户可以接着传下一个插件。
   */
  submitted?: { prNumber: number; prUrl: string };
}

/** `plugins/<id>__<author>` 的署名部分 —— 用来判断这条提交记录是不是当前账号的 */
function ownerOf(dir: string): string {
  const cut = dir.lastIndexOf("__");
  return cut >= 0 ? dir.slice(cut + 2) : "";
}

export function UploadDialog({
  t,
  locale,
  entries,
  removedIds,
  onRemoved,
  onRefresh,
  onChanged,
  onClose,
}: {
  t: TFn;
  locale: string;
  /** 清单里的条目：用来在条目真正上架（同 id 同版本）后把「我的提交」里那条记录收工，
   *  也用来列「我上传过的插件」（按署名归属） */
  entries: WorkshopEntry[];
  /** 父组件已确认下架（本地先藏起来、清单还没重算）的条目 id —— 这些行在「我的插件」里算待生效 */
  removedIds: string[];
  /** 通知父组件：这个 id 刚下架成功（立刻从中心里藏掉 + 轮询确认） */
  onRemoved: (id: string) => void;
  /** 请求父组件强拉一次清单（PR 合并 / 下架生效后，中心里要马上反映出来） */
  onRefresh: () => void;
  /** 提交记录有变化（父组件据此重算「还有没有未落地动作」并决定要不要轮询） */
  onChanged?: () => void;
  onClose: () => void;
}) {
  /**
   * 账号：**只认 GitHub 设备码登录**。令牌由主程序在登录成功那一刻直接写进 DPAPI 文件，
   * 面板要用时才通过一次性会话 key 取一次（不内置、不收粘贴）。
   */
  const auth = useGithubAuth(t);
  const token = auth.state.token;
  const login = auth.state.login;
  const [copied, setCopied] = useState(false);
  /** 账号区的即时提示（比如「还没连账号就点了提交」） */
  const [accountError, setAccountError] = useState<string | null>(null);

  const [drafts, setDrafts] = useState<Draft[]>([]);
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const [agreed, setAgreed] = useState(false);

  const [phase, setPhase] = useState<UploadPhase | null>(null);
  const [progress, setProgress] = useState<{ done: number; total: number } | null>(null);
  const [error, setError] = useState<string | null>(null);
  /** 刚提交成功的那一次（内联提示条，不是全屏浮层） */
  const [banner, setBanner] = useState<{ prUrl: string; prNumber: number } | null>(null);
  /** fork 落后（`ForkBehindError`）时的一步引导 */
  const [forkBlock, setForkBlock] = useState<{
    upstreamSha: string;
    syncUrl: string;
    reason: "behind" | "diverged";
  } | null>(null);
  /** 等了两分钟还没同步好：停止轮询，把"等你同步"那句撤掉（按钮与原因留着） */
  const [forkTimeout, setForkTimeout] = useState(false);
  /** PR 已开但 GitHub 判冲突（`UploadConflictError`） */
  const [conflict, setConflict] = useState<{ prUrl: string; prNumber: number } | null>(null);
  /** 自动续跑的触发器：fork 对齐的那一刻写一个时间戳，下面那个 effect 看到就重跑上传 */
  const [resumeAt, setResumeAt] = useState(0);
  /** 持久记录（localStorage）：已提交的上传（等合并 / 已合并 / 已关闭）+ 已提交的下架 */
  const [subs, setSubs] = useState<SubmissionStore>(() => readStore());
  /** 正在下架的目录（按钮显示 loading、其余禁用） */
  const [deleting, setDeleting] = useState<string | null>(null);
  /**
   * 已提交下架的目录。
   *
   * 提交后**不立刻**把这一行剔掉：保留这一行、压灰挂「已下架（待生效）」，
   * 等清单重算后条目真的消失，这行才跟着走。初值从持久记录取（弹窗重开仍在）。
   */
  const [deleted, setDeleted] = useState<string[]>(() =>
    readStore().takedowns.map((r) => r.dir),
  );
  const [deleteMsg, setDeleteMsg] = useState<string | null>(null);

  /**
   * 待确认的下架请求。
   *
   * 这里**不能**用 `window.confirm`：Tauri 会把它转发成 `plugin:dialog|confirm`，
   * 而插件中心是独立窗口，capability 只覆盖 main / splash / setup，没有 dialog 权限，
   * 结果就是面板直接白屏报 `Command plugin:dialog|confirm not allowed by ACL`。
   * 用自己的弹层既避开 ACL，也和面板其它弹层样式一致。
   */
  const [askRemove, setAskRemove] = useState<{
    id: string;
    dir: string;
    name: string;
    allowAny: boolean;
  } | null>(null);
  /**
   * 当前账号是不是仓库维护者：非维护者只能下架**自己署名的**目录；
   * 维护者才能删别人的。这只是界面层 —— 真正的闸门在「非维护者推不动 main + CI 校验署名」。
   */
  const [isMaintainer, setIsMaintainer] = useState(false);

  // 记录一变就通知父组件（决定要不要持续轮询清单）
  useEffect(() => {
    onChanged?.();
  }, [subs, onChanged]);

  // 登录后问一次仓库权限：维护者（admin / maintain）才能删别人的插件
  useEffect(() => {
    let alive = true;
    if (!token) {
      setIsMaintainer(false);
      return;
    }
    void canMaintain(token)
      .then((ok) => {
        if (alive) setIsMaintainer(ok);
      })
      .catch(() => {
        if (alive) setIsMaintainer(false);
      });
    return () => {
      alive = false;
    };
  }, [token]);

  /**
   * Esc 关闭（按层级退：下架确认 → 顶部提示条 → 整个弹窗）。
   * 上传进行中不许中途退出：此时关掉面板，人只会以为请求丢了。
   */
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || phase !== null) return;
      if (askRemove) {
        setAskRemove(null);
        return;
      }
      if (banner) {
        setBanner(null);
        return;
      }
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [askRemove, banner, onClose, phase]);

  /** 「我的提交」= 当前账号提交过、还没在中心里出现的那些 */
  const mySubs = useMemo(() => {
    if (!login) return [];
    return subs.uploads.filter((r) => ownerOf(r.dir).toLowerCase() === login.toLowerCase());
  }, [subs, login]);

  /** 「已完成」的那些（已合并 / 已关闭）——「清空已完成」只清这一批 */
  const doneSubs = useMemo(() => mySubs.filter((r) => r.state !== "pending"), [mySubs]);

  const forgetUpload = useCallback((dir: string) => setSubs(dropUpload(dir)), []);

  /** 一把清掉「已合并 / 已关闭」的记录（仍在等审核的保留，免得看不到进度） */
  const clearDoneSubs = useCallback(() => {
    setSubs(clearDoneUploads(login ?? ""));
  }, [login]);

  /**
   * 「我上传的插件」= 目录名后半段等于**当前登录名**的社区件（维护者额外看到别人的，
   * 挂「别人的」小标可删）。
   *
   * 归属按署名认、不按机器：目录名是 `plugins/<id>__<登录名>`，任何一台电脑登录同一个
   * 账号都能看到自己的插件。登录名大小写不敏感（GitHub 登录名不区分大小写）。
   */
  const mine = useMemo(() => {
    if (!login) return [];
    const out: { entry: WorkshopEntry; dir: string; pending: boolean }[] = [];
    for (const e of entries) {
      if (e.official) continue;
      const dir = communityDirFor(e);
      if (!dir) continue;
      const cut = dir.lastIndexOf("__");
      if (cut < 0) continue;
      if (dir.slice(cut + 2).toLowerCase() !== login.toLowerCase() && !isMaintainer) continue;
      // 用户点过「清除这条」：这一行不再占位置（插件在中心里仍然隐藏）
      if (subs.takedowns.some((r) => r.dir === dir && r.hidden)) continue;
      // 本会话提交的（deleted）或父组件已确认下架的（removedIds）都算「待生效」
      out.push({ entry: e, dir, pending: deleted.includes(dir) || removedIds.includes(e.id) });
    }
    return out;
  }, [entries, login, deleted, removedIds, isMaintainer, subs]);

  /** 目录 → 下架记录：灰条上写「待生效」还是「已下架」，看它有没有 `goneAt` */
  const takedownOf = useCallback(
    (dir: string) => subs.takedowns.find((r) => r.dir === dir) ?? null,
    [subs],
  );

  /**
   * 清除一条「已下架」记录：只是不再在「我上传的插件」里占一行。
   * 记录本身留着（`hidden` 标记），这样清单没重算之前这一行不会变回「下架」按钮。
   */
  const hideTakedown = useCallback(
    (dir: string) => setSubs(patchTakedown(dir, { hidden: true })),
    [],
  );

  /**
   * 记录收工：
   * - 下架：目录从 entries 消失 = 聚合脚本确认过了，持久记录可以删；
   * - 上传：条目出现在清单里且版本一致 = 已经上架，不再需要「等审批」的行。
   *
   * 只在真有变化时 setState，否则每次清单刷新都会重渲染一轮。
   */
  useEffect(() => {
    const dirs = new Set(
      entries.map((e) => communityDirFor(e)).filter((d): d is string => !!d),
    );
    // 「已经上架」要**按版本比**：迭代老插件时 id 本来就在清单里，
    // 只看 id 会在提交那一刻就把记录误删（用户就又看不到「等审批」了）。
    const live = new Map(
      entries.filter((e) => !e.official).map((e) => [e.id, e.version ?? ""]),
    );
    const cur = readStore();
    let changed = false;
    for (const rec of cur.takedowns) {
      if (!dirs.has(rec.dir)) {
        dropTakedown(rec.dir);
        changed = true;
      }
    }
    for (const rec of cur.uploads) {
      if (live.get(rec.id) === rec.version) {
        dropUpload(rec.dir);
        changed = true;
      }
    }
    if (changed) setSubs(readStore());
  }, [entries]);

  // 清单重算后已下架的目录会从 entries 里消失：把「孤儿」标记清掉，否则维护者
  // 手动恢复上架之后，那一行会永远只剩灰条、按钮回不来。
  useEffect(() => {
    if (!deleted.length) return;
    const present = new Set(
      entries.map((e) => communityDirFor(e)).filter((d): d is string => !!d),
    );
    const kept = deleted.filter((d) => present.has(d));
    if (kept.length !== deleted.length) setDeleted(kept);
  }, [entries, deleted]);

  /**
   * 记录被撤掉 → 灰条也要退回「可以下架」。
   * 面板的宽限期确认这次下架**没生效**（目录还在仓库里）时会撤掉记录。
   */
  useEffect(() => {
    const recorded = new Set(readStore().takedowns.map((r) => r.dir));
    setDeleted((prev) => {
      const next = prev.filter((d) => recorded.has(d));
      return next.length === prev.length ? prev : next;
    });
  }, [subs, removedIds]);

  /**
   * 下架到底生效了没有 —— **每 5 秒探一次目录**，不等清单。
   *
   * 探到目录 404 就落一个 `goneAt`：标签当场换成「已下架」，同时请面板强拉一次清单。
   * 用目录探测而不是清单：清单要等聚合脚本重算（实测 10 秒到 2 分半），
   * 而且本机的 GitHub 加速器还可能让清单再旧好几分钟。
   */
  const takedownKey = subs.takedowns.map((r) => `${r.dir}:${r.goneAt ? 1 : 0}`).join(",");
  useEffect(() => {
    const rows = readStore().takedowns.filter((r) => !r.goneAt);
    if (!rows.length) return;
    let alive = true;
    const tick = async () => {
      for (const rec of rows) {
        if (!alive) return;
        try {
          if (await probePluginDir(rec.dir)) {
            if (!alive) return;
            setSubs(patchTakedown(rec.dir, { goneAt: Date.now() }));
            onRefresh();
            // 一轮只探一个就够（探测是串行的，别把请求打满）
            return;
          }
        } catch {
          // 网络抖动 / 加速器抽风：下一轮再试
        }
      }
    };
    const first = window.setTimeout(() => void tick(), 1_200);
    const timer = window.setInterval(() => void tick(), 5_000);
    return () => {
      alive = false;
      window.clearTimeout(first);
      window.clearInterval(timer);
    };
  }, [takedownKey, onRefresh]);

  /**
   * 真正执行下架（确认弹层点「下架」后调用）。
   *
   * 维护者直推 main（即时生效、不留 issue 噪音）；直推被拒（403/404/409/422）退回
   * `[takedown]` issue 通道；普通作者直接走 issue 通道（不碰 fork，避开「fork 落后 →
   * 同步失败 → 404 变成没有权限」那条死路）。
   */
  const removeOne = useCallback(
    async (id: string, dir: string, name: string, allowAny: boolean) => {
      if (!token || !login) return;
      setDeleting(dir);
      setError(null);
      setDeleteMsg(null);
      // 刚上传成功的提示条会占住面板顶部，先收起来，免得下架的反馈被压在下面
      setBanner(null);
      try {
        if (isMaintainer) {
          try {
            await deletePluginsDirect({ token, login, dirs: [dir], onPhase: setPhase, allowAny });
            setDeleted((d) => [...d, dir]);
            // 直推已经删完了：目录当场就该从中心里消失，别等下一次刷新
            onRemoved(id);
            setSubs(addTakedown({ dir, id, name, mode: "direct", goneAt: Date.now() }));
            setDeleteMsg(t("uploadDeleteDone", { name }));
            return;
          } catch (e) {
            // 直推被拒（期间有人推了 main / 规则又加了限制）→ 退回 issue 通道，不能什么都不做
            if (!(e instanceof GhError && [403, 404, 409, 422].includes(e.status))) throw e;
          }
        }
        const out = await requestTakedown({ token, login, dirs: [dir], onPhase: setPhase, allowAny });
        setDeleted((d) => [...d, dir]);
        // 请求已经进闸门了：先在本地把它从中心里藏掉，父组件会轮询清单确认
        onRemoved(id);
        setSubs(
          addTakedown({
            dir,
            id,
            name,
            mode: "issue",
            issueNumber: out.issueNumber,
            issueUrl: out.issueUrl,
          }),
        );
        setDeleteMsg(t("uploadDeleteSubmitted", { number: out.issueNumber }));
      } catch (e) {
        setError(
          e instanceof UploadMessage
            ? t(e.key)
            : `${t("uploadFail")} — ${String((e as Error).message)}`,
        );
      } finally {
        setDeleting(null);
        setPhase(null);
      }
    },
    [isMaintainer, login, onRemoved, t, token],
  );

  /**
   * 上架的 PR 到哪一步了：开窗先问一次，之后每分钟问一次。
   * 一分钟而不是几秒：这是 api.github.com（未登录时限流 60 次/小时），
   * 而合并本来就要人点，秒级轮询没有意义。合并后立刻请面板重拉清单。
   */
  const uploadKey = subs.uploads
    .filter((r) => r.state === "pending")
    .map((r) => r.dir)
    .join(",");
  useEffect(() => {
    const rows = readStore().uploads.filter((r) => r.state === "pending");
    if (!rows.length) return;
    let alive = true;
    const tick = async () => {
      for (const rec of rows) {
        if (!alive) return;
        try {
          const state = await pullStatus(token, rec.prNumber);
          if (!alive) return;
          if (state === "open") {
            setSubs(patchUpload(rec.dir, { checkedAt: Date.now() }));
            continue;
          }
          setSubs(patchUpload(rec.dir, { state, checkedAt: Date.now() }));
          if (state === "merged") onRefresh();
        } catch {
          // 限流 / 离线：下一轮再问，界面上保持「等待审核」
        }
      }
    };
    const first = window.setTimeout(() => void tick(), 800);
    const timer = window.setInterval(() => void tick(), 60_000);
    return () => {
      alive = false;
      window.clearTimeout(first);
      window.clearInterval(timer);
    };
  }, [uploadKey, token, onRefresh]);

  /** 上传时的署名就是登录名（不匿名） */
  const author = login ?? "";

  /** 提交时间按当前语言格式化 */
  const atText = useCallback(
    (at: number) =>
      new Date(at).toLocaleString(locale, {
        month: "numeric",
        day: "numeric",
        hour: "2-digit",
        minute: "2-digit",
      }),
    [locale],
  );

  /** 还没提交的草稿：校验、计数、提交都只看这一批 */
  const pending = useMemo(() => drafts.filter((d) => !d.submitted), [drafts]);

  /** 每个草稿各自的校验结果（已提交的不再校验，它已经进闸门了） */
  const issuesByKey = useMemo(() => {
    const map = new Map<string, ReturnType<typeof validatePlugin>>();
    for (const d of pending) map.set(d.key, validatePlugin(d.form, d.files));
    return map;
  }, [pending]);

  /** 跨插件：两个目录撞成同一个 `plugins/<id>__<author>` 会互相覆盖 */
  const dupKeys = useMemo(() => {
    const seen = new Map<string, string>();
    const dup = new Set<string>();
    for (const d of pending) {
      const dir = `${d.form.id.trim()}__${author}`;
      const prev = seen.get(dir);
      if (prev) {
        dup.add(d.key);
        dup.add(prev);
      } else seen.set(dir, d.key);
    }
    return dup;
  }, [pending, author]);

  const errorCount = useMemo(() => {
    let n = 0;
    for (const issues of issuesByKey.values()) n += issues.filter((i) => i.level === "error").length;
    return n;
  }, [issuesByKey]);

  const busy = phase !== null;
  const active = pending.find((d) => d.key === activeKey) ?? null;
  const ready = pending.length > 0 && errorCount === 0 && dupKeys.size === 0;

  /** 把「选目录 / 选 zip」两种来源统一塞进 drafts：来源不同，落地形态一样 */
  const mergePicked = useCallback(
    (dirs: { dirName: string; files: { path: string; size: number; content: string }[] }[]) => {
      setDrafts((prev) => {
        const next = [...prev];
        let lastKey: string | null = null;
        for (const dir of dirs) {
          const files = pickedFromApp(dir.files);
          const mf = readManifest(files);
          const form: PluginForm = {
            ...EMPTY_FORM,
            lang: locale,
            ...(mf ?? {}),
            entry: mf?.entry ?? guessEntry(files),
          };
          const draft: Draft = {
            key: `${dir.dirName}#${next.length}-${Date.now()}`,
            dirName: dir.dirName,
            files,
            form,
            hasManifest: mf !== null,
          };
          // 同名目录再选一次 = 替换，不是并排两份
          const at = next.findIndex((d) => d.dirName === dir.dirName);
          if (at >= 0) next[at] = draft;
          else next.push(draft);
          lastKey = draft.key;
        }
        if (lastKey) setActiveKey(lastKey);
        return next;
      });
    },
    [locale],
  );

  const onPick = useCallback(async () => {
    // 系统对话框会抢焦点（面板是普通窗口，守位只是沿用口径）→ 先置守位
    void holdBlurGuard();
    try {
      const r = await panelApi.pickFolders();
      if (r.cancelled || r.dirs.length === 0) return;
      setError(null);
      mergePicked(r.dirs);
    } catch (e) {
      setError(
        e instanceof UploadMessage
          ? t(e.key)
          : `${t("uploadFail")} — ${String((e as Error).message)}`,
      );
    }
  }, [mergePicked, t]);

  /**
   * 选 zip 分发包：主程序在内存解压（剥掉多余的外层目录），回来的结构与选目录一致。
   * 这样作者不用先解压、也不用担心解压工具多套一层导致「缺 plugin.json」。
   */
  const onPickZip = useCallback(async () => {
    void holdBlurGuard();
    try {
      const r = await panelApi.pickPackages();
      if (r.cancelled || r.dirs.length === 0) return;
      setError(null);
      mergePicked(r.dirs);
    } catch (e) {
      setError(
        e instanceof UploadMessage
          ? t(e.key)
          : `${t("uploadFail")} — ${String((e as Error).message)}`,
      );
    }
  }, [mergePicked, t]);

  const removeDraft = (key: string) => {
    setDrafts((prev) => {
      const next = prev.filter((d) => d.key !== key);
      if (activeKey === key) setActiveKey(next[0]?.key ?? null);
      return next;
    });
  };

  const setField = <K extends keyof PluginForm>(key: K, value: PluginForm[K]) => {
    if (!active) return;
    setDrafts((prev) =>
      prev.map((d) => (d.key === active.key ? { ...d, form: { ...d.form, [key]: value } } : d)),
    );
  };

  const togglePerm = (perm: string) => {
    if (!active) return;
    const has = active.form.permissions.includes(perm);
    setField(
      "permissions",
      has
        ? active.form.permissions.filter((p) => p !== perm)
        : [...active.form.permissions, perm],
    );
  };

  /** 上传闸门（同步布尔量）：同一时刻只允许一次上传在飞 */
  const gateRef = useRef<UploadGate | null>(null);

  const submit = useCallback(async () => {
    if (!token || !login) {
      setAccountError(t("uploadNeedAccount"));
      return;
    }
    setAccountError(null);
    if (!agreed || !ready) return;
    /**
     * 连点 / 续跑撞车闸门：只靠 `busy`（state）不行 —— 下一帧才让按钮变灰；
     * 同一帧里「手工点上传」与「fork 同步完成的自动续跑」都可能进到这里。
     * ref 是同步的，所以门用 ref 关。
     */
    const gate = gateRef.current ?? createUploadGate();
    gateRef.current = gate;
    if (!gate.enter()) return;
    setError(null);
    setBanner(null);
    setForkBlock(null);
    setForkTimeout(false);
    setConflict(null);
    setPhase("fork");
    setProgress(null);
    const batch = pending;
    try {
      const items: UploadItem[] = batch.map((d) => ({
        author: author || login,
        form: d.form,
        files: d.files,
      }));
      const out = await uploadPlugins({
        token,
        login,
        items,
        onPhase: (p, done, total) => {
          setPhase(p);
          if (p === "upload" && done !== undefined && total !== undefined) {
            setProgress({ done, total });
          }
        },
      });
      // 这一批已经进闸门：转成「已提交」行（不可编辑、不可重复提交）
      setDrafts((prev) =>
        prev.map((d) =>
          batch.some((b) => b.key === d.key)
            ? { ...d, submitted: { prNumber: out.prNumber, prUrl: out.prUrl } }
            : d,
        ),
      );
      setActiveKey(null);
      // 落一份持久记录：关掉弹窗再打开，这一批仍然以「等待审核」挂在「我的提交」里
      setSubs(
        addUploads(
          batch.map((d) => ({
            dir: `${d.form.id.trim()}__${author}`,
            id: d.form.id.trim(),
            name: d.form.name.trim() || d.dirName,
            version: d.form.version.trim(),
            prNumber: out.prNumber,
            prUrl: out.prUrl,
          })),
        ),
      );
      setBanner({ prUrl: out.prUrl, prNumber: out.prNumber });
    } catch (e) {
      // fork 落后：这次**什么都没上传**（没建 blob / 分支 / PR），交给浏览器 Sync fork 后自动续跑
      if (e instanceof ForkBehindError) {
        setForkBlock({ upstreamSha: e.upstreamSha, syncUrl: e.syncUrl, reason: e.reason });
        setForkTimeout(false);
      } else if (e instanceof UploadConflictError) {
        setConflict({ prUrl: e.prUrl, prNumber: e.prNumber });
      } else if (e instanceof UploadMessage) {
        setError(t(e.key));
      } else if (e instanceof GhError) {
        if (e.status === 401) setError(t("uploadTokenInvalid"));
        else if (e.status === 403 || e.status === 429) setError(t("uploadRateLimited"));
        else setError(`${t("uploadFail")} — ${e.apiMessage}`);
      } else {
        setError(`${t("uploadFail")} — ${String((e as Error).message)}`);
      }
    } finally {
      gate.leave();
      setPhase(null);
      setProgress(null);
    }
  }, [agreed, author, login, pending, ready, t, token]);

  /** fork 落后时的自动续跑：盯 fork 的 head，一旦对齐上游就重跑上传 */
  useEffect(() => {
    if (!forkBlock || !token || !login) return;
    const target = forkBlock.upstreamSha;
    let alive = true;
    let timer = 0;
    let polls = 0;
    const tick = async () => {
      let head: string | null = null;
      try {
        head = await forkHeadSha(token, login);
      } catch {
        head = null;
      }
      if (!alive) return;
      if (head !== null && head === target) {
        setForkBlock(null);
        setResumeAt(Date.now());
        return;
      }
      polls += 1;
      if (polls >= FORK_SYNC_MAX_POLLS) {
        setForkTimeout(true);
        return;
      }
      timer = window.setTimeout(() => void tick(), FORK_SYNC_POLL_MS);
    };
    timer = window.setTimeout(() => void tick(), FORK_SYNC_POLL_MS);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [forkBlock, login, token]);

  /** 真正执行续跑；用 ref 记录「这个时间戳已经消费过」，避免改表单引发重复提交 */
  const resumedAt = useRef(0);
  useEffect(() => {
    if (resumeAt === 0 || resumedAt.current === resumeAt) return;
    resumedAt.current = resumeAt;
    void submit();
  }, [resumeAt, submit]);

  const phaseText = useMemo(() => {
    if (phase === "fork") return t("uploadPhaseFork");
    if (phase === "upload")
      return t("uploadPhaseUpload", {
        done: progress?.done ?? 0,
        total: progress?.total ?? 0,
      });
    if (phase === "commit") return t("uploadPhaseCommit");
    if (phase === "pr") return t("uploadPhasePr");
    return "";
  }, [phase, progress, t]);

  const activeIssues = active ? (issuesByKey.get(active.key) ?? []) : [];

  return (
    <div className="ws-backdrop" onClick={() => !busy && onClose()}>
      <div
        className="ws-upload"
        role="dialog"
        aria-modal="true"
        aria-label={t("uploadTitle")}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="ws-upload-head">
          <Upload size={14} strokeWidth={1.5} />
          <h2 className="ws-upload-title">{t("uploadTitle")}</h2>
          <button className="ws-clear" onClick={onClose} disabled={busy} aria-label={t("uploadClose")}>
            <X size={14} strokeWidth={2} />
          </button>
        </div>

        <div className="ws-upload-body">
          <p className="ws-upload-intro">{t("uploadIntro")}</p>

          {/* 上传前先把 ID 规范说清楚：不是 `AM-XXX-XXX` 的插件**不允许提交** */}
          <p className="ws-up-idrule">
            <AlertTriangle size={12} strokeWidth={1.8} />
            <span>{t("uploadIdRule")}</span>
          </p>

          {/* 刚提交成功：内联提示条（不是全屏浮层） */}
          {banner && (
            <div className="ws-up-banner">
              <span className="ws-up-banner-icon">
                <Check size={13} strokeWidth={2.6} />
              </span>
              <div className="ws-up-banner-text">
                <strong>{t("uploadSuccessTitle")}</strong>{" "}
                {t("uploadSuccessInline", { number: banner.prNumber })}
                <div className="ws-up-banner-note">{t("uploadPendingMerge")}</div>
              </div>
              <button
                className="ws-linkbtn ws-up-banner-link"
                onClick={() => void panelApi.openUrl(banner.prUrl)}
              >
                {t("uploadOpenPr")}
              </button>
              <button
                className="ws-banner-close"
                onClick={() => setBanner(null)}
                aria-label={t("uploadClose")}
              >
                <X size={13} strokeWidth={2} />
              </button>
            </div>
          )}

          {/* fork 落后：**一步**引导，不是错误 */}
          {forkBlock && (
            <div className="ws-up-banner">
              <span className="ws-up-banner-icon">
                <AlertTriangle size={13} strokeWidth={2.4} />
              </span>
              <div className="ws-up-banner-text">
                <strong>{t("uploadForkBehind")}</strong>
                <div className="ws-up-banner-note">{t("uploadForkBehindHint")}</div>
                {!forkTimeout && (
                  <div className="ws-up-banner-note ws-up-device-wait">
                    <LoaderCircle size={12} className="ws-spin" />
                    {t("uploadForkSynced")}
                  </div>
                )}
              </div>
              <button
                className="ws-linkbtn ws-up-banner-link"
                onClick={() => void panelApi.openUrl(forkBlock.syncUrl)}
              >
                {t("uploadForkOpen")}
              </button>
              <button
                className="ws-banner-close"
                onClick={() => setForkBlock(null)}
                aria-label={t("uploadClose")}
              >
                <X size={13} strokeWidth={2} />
              </button>
            </div>
          )}

          {/* PR 已开但 GitHub 判它冲突：两个确定的出口（再传一次 / 打开 PR） */}
          {conflict && (
            <div className="ws-up-banner">
              <span className="ws-up-banner-icon">
                <AlertTriangle size={13} strokeWidth={2.4} />
              </span>
              <div className="ws-up-banner-text">
                <strong>{t("uploadConflict")}</strong>
                <div className="ws-up-banner-note">#{conflict.prNumber}</div>
              </div>
              <button
                className="ws-linkbtn ws-up-banner-link"
                onClick={() => void submit()}
                disabled={busy}
              >
                {t("uploadSubmit", { count: pending.length })}
              </button>
              <button
                className="ws-linkbtn ws-up-banner-link"
                onClick={() => void panelApi.openUrl(conflict.prUrl)}
              >
                {t("uploadOpenPr")}
              </button>
              <button
                className="ws-banner-close"
                onClick={() => setConflict(null)}
                aria-label={t("uploadClose")}
              >
                <X size={13} strokeWidth={2} />
              </button>
            </div>
          )}

          {/* ① 账号 —— 只走 GitHub 设备码登录 */}
          <section className="ws-up-sec">
            <h3 className="ws-up-sec-title">{t("uploadAccountTitle")}</h3>
            {login ? (
              <div className="ws-up-account">
                <span className="ws-up-login">
                  <Check size={12} strokeWidth={2.4} />@{login}
                </span>
                <button className="ws-linkbtn" onClick={() => void auth.signOut()} disabled={busy}>
                  {t("uploadSignOut")}
                </button>
              </div>
            ) : !auth.state.configured ? (
              <p className="ws-up-hint ws-up-hint-warn">{t("uploadNotConfigured")}</p>
            ) : auth.state.device ? (
              <div className="ws-up-device">
                <p className="ws-up-hint">{t("uploadDeviceHint")}</p>
                <div className="ws-up-device-row">
                  <code className="ws-up-code">{auth.state.device.userCode}</code>
                  <button
                    className="ws-iconbtn"
                    aria-label={t("uploadDeviceCopy")}
                    title={t("uploadDeviceCopy")}
                    onClick={() => {
                      void auth.copyCode().then((ok) => {
                        if (!ok) return;
                        setCopied(true);
                        window.setTimeout(() => setCopied(false), 1600);
                      });
                    }}
                  >
                    {copied ? (
                      <Check size={13} strokeWidth={2.2} />
                    ) : (
                      <Copy size={13} strokeWidth={1.8} />
                    )}
                  </button>
                  <button
                    className="ws-cta"
                    onClick={() =>
                      void panelApi.openUrl(auth.state.device!.verificationUri).catch(() => {})
                    }
                  >
                    <ExternalLink size={12} strokeWidth={1.8} />
                    {t("uploadDeviceOpen")}
                  </button>
                </div>
                <p className="ws-up-hint ws-up-device-wait">
                  <LoaderCircle size={12} className="ws-spin" />
                  {t("uploadDeviceWaiting")}
                </p>
                <button className="ws-linkbtn" onClick={auth.cancel}>
                  {t("uploadDeviceCancel")}
                </button>
              </div>
            ) : (
              <>
                <button
                  className="ws-cta"
                  onClick={() => void auth.start()}
                  disabled={auth.state.status === "starting"}
                >
                  {auth.state.status === "starting" ? (
                    <LoaderCircle size={13} className="ws-spin" />
                  ) : (
                    <LogIn size={13} strokeWidth={1.8} />
                  )}
                  {t("uploadSignIn")}
                </button>
                <p className="ws-up-hint">{t("uploadSignInHint")}</p>
                <p className="ws-up-hint">{t("uploadPurpose")}</p>
              </>
            )}
            {(accountError ?? auth.state.error) && (
              <p className="ws-up-error">{accountError ?? auth.state.error}</p>
            )}
          </section>

          {/* ①a 我的提交：已开 PR、还在等自动校验 / 合并的那些（持久，关掉弹窗再开仍在） */}
          {mySubs.length > 0 && (
            <section className="ws-up-sec">
              <h3 className="ws-up-sec-title">
                {t("uploadSubsTitle")}
                {doneSubs.length > 0 && (
                  <button className="ws-up-headlink" onClick={clearDoneSubs}>
                    {t("uploadSubsClearDone")}
                  </button>
                )}
              </h3>
              <p className="ws-up-hint">{t("uploadSubsHint")}</p>
              <ul className="ws-up-list">
                {mySubs.map((r) => (
                  <li key={r.dir} className="ws-up-item">
                    <span className="ws-up-item-main" style={{ cursor: "default" }}>
                      <span className="ws-up-item-name">
                        {r.name}
                        <span
                          className={r.state === "merged" ? "ws-up-donetag" : "ws-up-tag-pending"}
                        >
                          {r.state === "merged"
                            ? t("uploadSubsMerged")
                            : r.state === "closed"
                              ? t("uploadSubsClosed")
                              : t("uploadSubsPending")}
                        </span>
                      </span>
                      <span className="ws-up-item-meta">
                        v{r.version} · #{r.prNumber} · {atText(r.at)}
                      </span>
                    </span>
                    <button
                      className="ws-up-iconbtn"
                      onClick={() => void panelApi.openUrl(r.prUrl)}
                      aria-label={t("uploadOpenPr")}
                      title={t("uploadOpenPr")}
                    >
                      <ExternalLink size={13} strokeWidth={1.5} />
                    </button>
                    <button
                      className="ws-up-iconbtn"
                      onClick={() => forgetUpload(r.dir)}
                      aria-label={t("uploadRemove")}
                      title={t("uploadRemove")}
                    >
                      <X size={13} strokeWidth={1.6} />
                    </button>
                  </li>
                ))}
              </ul>
            </section>
          )}

          {/* ①b 我上传过的插件：下架入口。
              归属按**署名**认，不按"这台电脑"：目录名是 `plugins/<id>__<登录名>`，
              所以换任何一台电脑登录同一个账号都能看到自己的插件。 */}
          {login && mine.length > 0 && (
            <section className="ws-up-sec">
              <h3 className="ws-up-sec-title">{t("uploadMineTitle")}</h3>
              <p className="ws-up-hint">{t("uploadMineHint")}</p>
              <ul className="ws-up-list">
                {mine.map(({ entry: e, dir, pending }) => (
                  <li
                    key={dir}
                    className={"ws-up-item" + (pending ? " ws-up-item-pending" : "")}
                  >
                    <span className="ws-up-item-main" style={{ cursor: "default" }}>
                      <span className="ws-up-item-name">
                        {e.name}
                        {!pending && ownerOf(dir) !== login && (
                          <span className="ws-up-item-tag">{t("uploadOwnerTag")}</span>
                        )}
                      </span>
                      <span className="ws-up-item-meta">
                        v{e.version} · plugins/{dir}
                      </span>
                    </span>
                    {pending ? (
                      // 已提交、等清单重算：右侧按钮换成灰标签，避免「再点一次」造出重复请求。
                      // 目录探测确认仓库里已经没了 → 文案从「待生效」变「已下架」。
                      <>
                        <span className="ws-up-tag-pending">
                          {takedownOf(dir)?.goneAt
                            ? t("uploadDeleteDoneTag")
                            : t("uploadDeletePendingTag")}
                        </span>
                        <button
                          className="ws-up-iconbtn"
                          onClick={() => hideTakedown(dir)}
                          aria-label={t("uploadRecRemove")}
                          title={t("uploadRecRemove")}
                        >
                          <X size={13} strokeWidth={1.6} />
                        </button>
                      </>
                    ) : (
                      <button
                        className="ws-linkbtn"
                        onClick={() =>
                          setAskRemove({
                            id: e.id,
                            dir,
                            name: e.name,
                            allowAny: ownerOf(dir) !== login,
                          })
                        }
                        disabled={deleting !== null}
                      >
                        {deleting === dir ? t("uploadDeleting") : t("uploadDelete")}
                      </button>
                    )}
                  </li>
                ))}
              </ul>
              {deleteMsg && <p className="ws-up-hint">{deleteMsg}</p>}
            </section>
          )}

          {/* ② 目录（可多选） */}
          <section className="ws-up-sec">
            <h3 className="ws-up-sec-title">{t("uploadPickTitle")}</h3>
            <div className="ws-up-pickrow">
              <button className="ws-cta" onClick={() => void onPick()} disabled={busy}>
                <FolderOpen size={13} strokeWidth={1.5} />
                {pending.length ? t("uploadRepick") : t("uploadPick")}
              </button>
              <button className="ws-btn ws-btn-ghost" onClick={() => void onPickZip()} disabled={busy}>
                <FileArchive size={13} strokeWidth={1.5} />
                {t("uploadPickZip")}
              </button>
              {pending.length > 0 && (
                <span className="ws-up-pickmeta">{t("uploadCount", { count: pending.length })}</span>
              )}
            </div>

            {drafts.length > 0 && (
              <ul className="ws-up-list">
                {drafts.map((d) => {
                  const errs = (issuesByKey.get(d.key) ?? []).filter((i) => i.level === "error").length;
                  const isDup = dupKeys.has(d.key);
                  const done = d.submitted;
                  const bad = !done && (errs > 0 || isDup || !d.hasManifest);
                  return (
                    <li
                      key={d.key}
                      className={
                        "ws-up-item" +
                        (d.key === activeKey && !done ? " ws-up-item-on" : "") +
                        (bad ? " ws-up-item-bad" : "") +
                        (done ? " ws-up-item-done" : "")
                      }
                    >
                      <button
                        className="ws-up-item-main"
                        onClick={() => !done && setActiveKey(d.key)}
                        disabled={!!done}
                      >
                        <span className="ws-up-item-name">
                          {d.form.name || d.dirName}
                          {done && (
                            <span className="ws-up-donetag">
                              {t("uploadSubmittedTag", { number: done.prNumber })}
                            </span>
                          )}
                        </span>
                        <span className="ws-up-item-meta">
                          v{d.form.version || "?"} · {d.form.id || "—"}
                        </span>
                        <span
                          className="ws-up-item-state"
                          title={
                            done
                              ? t("uploadSubmittedHint")
                              : errs > 0
                                ? t("uploadItemErrors", { count: errs })
                                : undefined
                          }
                        >
                          {done
                            ? t("uploadSubmittedHint")
                            : isDup
                              ? t("uploadDup")
                              : !d.hasManifest
                                ? t("uploadNoManifest")
                                : errs > 0
                                  ? t("uploadItemErrors", { count: errs })
                                  : t("uploadItemOk")}
                        </span>
                      </button>
                      {done ? (
                        <button
                          className="ws-up-iconbtn"
                          onClick={() => void panelApi.openUrl(done.prUrl)}
                          aria-label={t("uploadOpenPr")}
                          title={t("uploadOpenPr")}
                        >
                          <ExternalLink size={13} strokeWidth={1.5} />
                        </button>
                      ) : (
                        <button
                          className="ws-up-iconbtn"
                          onClick={() => removeDraft(d.key)}
                          disabled={busy}
                          aria-label={t("uploadRemove")}
                        >
                          <Trash2 size={13} strokeWidth={1.5} />
                        </button>
                      )}
                    </li>
                  );
                })}
              </ul>
            )}
          </section>

          {/* ③ 当前选中的那个插件的清单 */}
          {active && (
            <section className="ws-up-sec">
              <h3 className="ws-up-sec-title">
                {t("uploadFormTitle")} · {active.dirName}
                <span className="ws-up-signas">{t("uploadSignAs", { login: author })}</span>
              </h3>
              <div className="ws-up-grid">
                <label className="ws-up-field" title={t("fIdTip")}>
                  <span className="ws-up-tip">{t("fId")}</span>
                  <input
                    className="ws-input"
                    value={active.form.id}
                    onChange={(e) => setField("id", e.target.value)}
                    placeholder="AM-MY-PLUGIN"
                    spellCheck={false}
                  />
                </label>
                <label className="ws-up-field" title={t("fNameTip")}>
                  <span className="ws-up-tip">
                    {t("fName")}
                    <span
                      className={
                        "ws-up-count" +
                        ([...active.form.name].length > MAX_NAME ? " ws-up-count-bad" : "")
                      }
                    >
                      {[...active.form.name].length}/{MAX_NAME}
                    </span>
                  </span>
                  <input
                    className="ws-input"
                    value={active.form.name}
                    onChange={(e) => setField("name", e.target.value)}
                  />
                </label>
                <label className="ws-up-field" title={t("fVersionTip")}>
                  <span className="ws-up-tip">{t("fVersion")}</span>
                  <input
                    className="ws-input"
                    value={active.form.version}
                    onChange={(e) => setField("version", e.target.value)}
                    placeholder="1.0.0"
                    spellCheck={false}
                  />
                </label>
                <label className="ws-up-field" title={t("fEntryTip")}>
                  <span className="ws-up-tip">{t("fEntry")}</span>
                  <input
                    className="ws-input"
                    value={active.form.entry}
                    onChange={(e) => setField("entry", e.target.value)}
                    placeholder="main.py"
                    spellCheck={false}
                  />
                </label>
                <label className="ws-up-field" title={t("fRuntimeTip")}>
                  <span className="ws-up-tip">{t("fRuntime")}</span>
                  <select
                    className="ws-input"
                    value={active.form.runtime ?? "none"}
                    onChange={(e) =>
                      setField(
                        "runtime",
                        e.target.value === "none" ? null : (e.target.value as "python" | "node"),
                      )
                    }
                  >
                    <option value="none">{t("fRuntimeNone")}</option>
                    <option value="python">Python</option>
                    <option value="node">Node</option>
                  </select>
                </label>
                <label className="ws-up-field" title={t("fApiLevelTip")}>
                  <span className="ws-up-tip">{t("fApiLevel")}</span>
                  <input
                    className="ws-input"
                    type="number"
                    min={1}
                    value={active.form.apiLevel}
                    onChange={(e) => setField("apiLevel", Number(e.target.value) || 0)}
                  />
                </label>
                <label className="ws-up-field ws-up-wide">
                  <span>{t("fBrief", { max: 200 })}</span>
                  <input
                    className="ws-input"
                    value={active.form.brief}
                    maxLength={200}
                    onChange={(e) => setField("brief", e.target.value)}
                  />
                </label>
                <label className="ws-up-field ws-up-wide">
                  <span>{t("fDetail", { max: 1000 })}</span>
                  <textarea
                    className="ws-input ws-up-textarea"
                    value={active.form.detail}
                    maxLength={1000}
                    rows={3}
                    onChange={(e) => setField("detail", e.target.value)}
                  />
                </label>
              </div>

              {/* 权限：标识符原样（要写进 plugin.json，翻了就对不上），旁边跟一句当前语言的说明 */}
              <div className="ws-up-perms">
                <span className="ws-up-field-label ws-up-tip" title={t("fPermsTip")}>
                  {t("fPerms")}
                </span>
                <div className="ws-up-permlist">
                  {PERMS.map((p) => {
                    const desc = t(`perm.${p}`);
                    return (
                      <label key={p} className="ws-up-perm" title={`${p} — ${desc}`}>
                        <input
                          type="checkbox"
                          checked={active.form.permissions.includes(p)}
                          onChange={() => togglePerm(p)}
                        />
                        <code>{p}</code>
                        <span className="ws-up-perm-desc">{desc}</span>
                      </label>
                    );
                  })}
                </div>
                {active.form.permissions.some((p) =>
                  (DANGEROUS_PERMS as readonly string[]).includes(p),
                ) && <div className="ws-up-perm-note">{t("fPermsDanger")}</div>}
              </div>

              {activeIssues.length > 0 && (
                <ul className="ws-up-issues">
                  {activeIssues.map((i, n) => (
                    <li
                      key={n}
                      className={`ws-up-issue ws-up-issue-${i.level === "error" ? "err" : "warn"}`}
                      title={
                        i.key === "uploadErrExt"
                          ? t("uploadRefusedExt", { exts: DENIED_EXTS.join(" ") })
                          : undefined
                      }
                    >
                      <AlertTriangle size={12} strokeWidth={1.8} />
                      {t(i.key, i.vars)}
                    </li>
                  ))}
                </ul>
              )}
            </section>
          )}

          {/* ④ 规则 */}
          <section className="ws-up-sec">
            <h3 className="ws-up-sec-title">{t("uploadRulesTitle")}</h3>
            <ul className="ws-up-rules">
              <li>{t("uploadRule1")}</li>
              <li>{t("uploadRule2")}</li>
              <li>{t("uploadRule3")}</li>
              <li>{t("uploadRule4")}</li>
              <li>{t("uploadRule5")}</li>
            </ul>
            <label className="ws-up-agree">
              <input type="checkbox" checked={agreed} onChange={(e) => setAgreed(e.target.checked)} />
              <span>{t("uploadAgree")}</span>
            </label>
          </section>

          {error && <p className="ws-up-error">{error}</p>}
        </div>

        <div className="ws-upload-foot">
          {busy ? (
            <span className="ws-up-phase">
              <LoaderCircle size={13} className="ws-spin" />
              {phaseText}
            </span>
          ) : (
            <span className="ws-up-phase ws-up-footnote">
              {pending.length > 0 && !agreed
                ? t("uploadNeedAgree")
                : pending.length > 0
                  ? t("uploadPendingMerge")
                  : ""}
            </span>
          )}
          <button
            className="ws-cta ws-up-submit"
            onClick={() => (pending.length === 0 ? onClose() : void submit())}
            disabled={busy || (pending.length > 0 && (!token || !login || !agreed || !ready))}
          >
            {pending.length === 0 ? t("uploadClose") : t("uploadSubmit", { count: pending.length })}
          </button>
        </div>

        {/* 下架确认：用自己的弹层（见 askRemove 的注释，window.confirm 会被 ACL 拦） */}
        {askRemove && (
          <div
            className="ws-ask-mask"
            onClick={() => deleting === null && setAskRemove(null)}
          >
            <div
              className="ws-ask"
              role="alertdialog"
              aria-modal="true"
              aria-label={t("uploadDelete")}
              onClick={(e) => e.stopPropagation()}
            >
              <span className="ws-ask-icon">
                <AlertTriangle size={20} strokeWidth={2} />
              </span>
              <h2 className="ws-ask-title">{t("uploadDelete")}</h2>
              <p className="ws-ask-body">{t("uploadDeleteConfirm", { name: askRemove.name })}</p>
              <div className="ws-ask-foot">
                <button
                  className="ws-linkbtn"
                  onClick={() => setAskRemove(null)}
                  disabled={deleting !== null}
                >
                  {t("uploadDeviceCancel")}
                </button>
                <button
                  className="ws-cta ws-cta-danger"
                  onClick={() => {
                    const target = askRemove;
                    setAskRemove(null);
                    void removeOne(target.id, target.dir, target.name, target.allowAny);
                  }}
                  disabled={deleting !== null}
                >
                  {t("uploadDelete")}
                </button>
              </div>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
