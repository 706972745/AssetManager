/**
 * 「Esc 只关最上层」的极小模态栈（AM-0018 / OBS-1）。
 *
 * 症状（`qa-081-out/p18-full-regression.md` OBS-1、`docs/agent-rules/pitfalls.md` #146）：
 * 设置面板在 `window` capture 期把 Esc 一口吃掉（`preventDefault + stopImmediatePropagation
 * + onClose`），完全不看上面还叠着谁 —— 于是「清理无主占位 / 重置分类数据」的确认框
 * 孤悬屏上、再按 Esc 也关不掉；同一根因还波及设置里的「选择要导出的库」、语言下拉、
 * 快捷键录制态。
 *
 * 解法：把「这一下 Esc 归谁」收口到一个全局的 LIFO 栈。
 *   · 每层叠层（设置面板自己也算一层）打开时 `useEscLayer(true, handler)` 入栈，
 *     关闭/卸载时出栈；
 *   · 全模块**只有一个** capture 期 keydown 监听（有层才装、栈空就摘），永远只调
 *     **栈顶**那一层的 handler，并就地 `preventDefault + stopImmediatePropagation`
 *     —— 这一下 Esc 因此不会再漏给下层（设置），也不会触发 App 的全局快捷键；
 *   · 后入栈 = 后打开。设置里所有可叠开的层（维护框 / 选库 / 语言下拉 / 录制 /
 *     一句话确认）都是设置打开**之后**才入栈的，所以栈顶顺序天然等于视觉上的「由顶到底」。
 *
 * 纪律：零依赖、零可见 UI；不新增文案、不改各框的按钮语义与写库条件、不改遮罩点击。
 */
import { useEffect, useRef } from "react";

/** 一层叠层的 Esc 处理器：只做「关掉这一层」这一件事（等价于该层自己的「取消」）。 */
export type EscHandler = () => void;

interface Layer {
  /** 入栈时发的令牌，出栈只认它（拿过期令牌调用是安全的空操作） */
  token: number;
  handler: EscHandler;
}

/** 栈：下标越大越靠上（后入栈 = 后打开 = 先被 Esc 关掉）。 */
const layers: Layer[] = [];
/** 令牌发号器，从 1 开始；0 表示「当前没入栈」。 */
let seq = 0;
/** 唯一的 keydown 监听是否已装上（有层才装，栈空就摘 —— 不留常驻监听）。 */
let listening = false;

/**
 * 唯一的 Esc 监听：只认栈顶，且这一下不再往下传。
 *
 * 必须是 capture 期：`Settings` / `LangSelect` / `App` 的监听都挂在 `window` 上，
 * 而 `stopImmediatePropagation` 只对**同目标、后注册**的监听有效 —— 这正是原来
 * 设置面板能把 App 的全局 Esc 挡掉的机制，现在由栈统一执行。
 */
function onKeyDown(e: KeyboardEvent): void {
  if (e.key !== "Escape") return;
  /* 输入法组合态里的那一下 Esc 是「取消候选词」，不是「关这一层的窗口」
     —— 与 `App.tsx` 全局 handler 的同一条规则（`isComposing || keyCode === 229`）对齐。
     重置框的确认词是中文（「清空」），不挡这一下就会把正在拼字的输入当成关框。 */
  if (e.isComposing || e.keyCode === 229) return;
  const top = layers[layers.length - 1];
  if (!top) return;
  e.preventDefault();
  e.stopImmediatePropagation();
  top.handler();
}

function listen(): void {
  if (listening) return;
  window.addEventListener("keydown", onKeyDown, true);
  listening = true;
}

function unlisten(): void {
  if (!listening) return;
  window.removeEventListener("keydown", onKeyDown, true);
  listening = false;
}

/** 入栈一层，返回它的令牌（出栈时交回 `releaseEscLayer`）。 */
export function pushEscLayer(handler: EscHandler): number {
  const token = ++seq;
  layers.push({ token, handler });
  listen();
  return token;
}

/** 出栈。令牌过期 / 已被摘掉 / 根本没入过栈都安全（幂等空操作）。 */
export function releaseEscLayer(token: number): void {
  if (token === 0) return;
  const i = layers.findIndex((l) => l.token === token);
  if (i < 0) return;
  layers.splice(i, 1);
  if (layers.length === 0) unlisten();
}

/** 这一层现在是不是栈顶（上面还有别的叠层时为 false；没入栈也返回 false）。 */
export function isTopEscLayer(token: number): boolean {
  if (token === 0 || layers.length === 0) return false;
  return layers[layers.length - 1].token === token;
}

/** 栈里当前有几层（诊断 / 断言用；不参与业务判断）。 */
export function escLayerDepth(): number {
  return layers.length;
}

export interface EscLayerHandle {
  /** 当前这一层是否位于最上层（上面还有别的叠层时为 false） */
  isTop: () => boolean;
}

/**
 * React 版入栈：`active` 为真时入栈、为假/卸载时出栈。
 *
 * `handler` 走 latest-ref（照 `lib/useEvent.ts` 的做法）：调用方每次渲染都会给一个新
 * 闭包，但**只有 `active` 变化才重新入栈** —— 否则设置面板每次重渲都要重新入栈，
 * 它会跑到最上层，把叠在它上面的维护框挤到下面去（栈序一乱，Esc 就又关错层）。
 *
 * 返回值是**稳定引用**，可以放进闭包里直接调 `handle.isTop()`。
 */
export function useEscLayer(active: boolean, handler: EscHandler): EscLayerHandle {
  const handlerRef = useRef<EscHandler>(handler);
  handlerRef.current = handler;

  const tokenRef = useRef<number>(0);
  const handleRef = useRef<EscLayerHandle | null>(null);
  const handle: EscLayerHandle = handleRef.current ?? {
    isTop: () => isTopEscLayer(tokenRef.current),
  };
  handleRef.current = handle;

  useEffect(() => {
    if (!active) return;
    const token = pushEscLayer(() => handlerRef.current());
    tokenRef.current = token;
    return () => {
      tokenRef.current = 0;
      releaseEscLayer(token);
    };
  }, [active]);

  return handle;
}
