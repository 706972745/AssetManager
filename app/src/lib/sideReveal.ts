import { useSyncExternalStore } from "react";

/**
 * 侧栏（Tree 抽屉 + 三块停靠面板）的「临时展开」信号 —— p15（owner 2026-12-15 18:47）：
 *
 * 1. 在侧栏外新建分类（主界面右键「新建分组 / 新建快照」、快照弹层新建、从分组创建快照、
 *    新建自动标签…）后，侧栏与对应的分组 / 快照 / 标签面板必须**自动展开**并露出新行；
 * 2. 侧栏里的就地输入（新建标签 / 分组 / 快照、改名、过滤框聚焦）期间，抽屉不许被
 *    「指针离开左缘」自动收起（否则打字时鼠标一动侧栏就滑走，按回车建完了也看不到新行）。
 *
 * 与 `dockHover`（指针悬停展开）分开：
 * - `revealSideDock(id, ms)` 是**限时**强制展开：到期自动释放，不改变用户的固定 / 收起偏好；
 *   Tree 在 `.is-open` 判定里 OR 它、面板在 `open` 判定里 OR 它。指针在期限内移进面板，
 *   常规的 `activeDock` / `focusHold` 会接管，到期后照常保持。
 * - `setSideHold(key, on)` 是**按住**（计数式）：编辑 / 输入状态结束才释放；期间 Tree
 *   不自动收起，但不强制展开（面板自己的 `adding` / `creating` 等条件负责展开）。
 * - 用户在侧栏外点击（Tree `closeNow`）时清掉 reveal，避免「点了外面还弹回来」。
 */
export type SideDock = "collections" | "snapshots" | "tags";

const REVEAL_MS = 3000;

let reveal: { dock: SideDock; nonce: number } | null = null;
let timer: number | null = null;
let nonce = 0;
const subs = new Set<() => void>();
const holds = new Set<string>();

function emit() {
  for (const f of subs) f();
}

export function revealSideDock(dock: SideDock, ms: number = REVEAL_MS) {
  nonce += 1;
  reveal = { dock, nonce };
  if (timer !== null) window.clearTimeout(timer);
  timer = window.setTimeout(() => {
    timer = null;
    reveal = null;
    emit();
  }, Math.max(400, ms));
  emit();
}

export function clearSideReveal() {
  if (timer !== null) {
    window.clearTimeout(timer);
    timer = null;
  }
  if (reveal === null) return;
  reveal = null;
  emit();
}

/** 编辑态按住（幂等；同 key 重复调用不叠加）。 */
export function setSideHold(key: string, on: boolean) {
  if (on === holds.has(key)) return;
  if (on) holds.add(key);
  else holds.delete(key);
  emit();
}

export function useSideReveal(): SideDock | null {
  return useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => {
        subs.delete(cb);
      };
    },
    () => reveal?.dock ?? null,
    () => null,
  );
}

export function useSideHeld(): boolean {
  return useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => {
        subs.delete(cb);
      };
    },
    () => holds.size > 0,
    () => false,
  );
}
