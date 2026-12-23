/**
 * 插件中心面板在主窗里的两个 hook + 一个「通知一句」（AM-0042 · M3）。
 *
 * 为什么集中一份：
 * - 「面板装了没有」有三处要同一个口径（标题栏 Puzzle / 设置页那张卡 / 自动更新节拍）；
 *   各写一份 `useEffect` 迟早对不上；
 * - 真相**只在后端**（`am_workshop_panel_status`：prefs 标记 `workshopInstalled`
 *   **且** `<data>/workshop/workshop.html` 真在 —— 用户手删目录也算没装）。
 *   前端不留第二份状态，只用 DOM 事件 `workshop-panel-changed` 让三处同步。
 *
 * 事件口径（design §8 第 1 条，别新造）：
 * - `workshop-panel-changed` 是 **DOM 事件**（`window`，主窗内），不是 Tauri 事件；
 * - `workshop:progress` 是 Tauri 事件（后端 → 主窗，由 `PluginCenterCard` 自己订阅）。
 */
import { useEffect, useRef, useState } from "react";
import { source } from "../data/source";

/** 让标题栏入口与设置页同步（DOM 事件，不是 Tauri 事件） */
export function notifyWorkshopPanelChanged(): void {
  if (typeof window === "undefined") return;
  window.dispatchEvent(new Event("workshop-panel-changed"));
}

/**
 * 面板装了没有。
 *
 * 挂载时问一次后端；之后每次 `workshop-panel-changed`（下载 / 卸载 / 自动更新之后
 * 由 `PluginCenterCard` 或 `useWorkshopPanelAutoUpdate` 发）再问一次。
 * 后端还没起来 / 调用失败 → 当作没装（宁可入口不出现，也不要摆一个点了报错的按钮）。
 */
export function useWorkshopPanelInstalled(): boolean {
  const [installed, setInstalled] = useState(false);

  useEffect(() => {
    let alive = true;
    const refresh = () => {
      void source
        .workshopPanelStatus()
        .then((s) => {
          if (alive) setInstalled(s.installed);
        })
        .catch(() => {
          // 后端还没起来（老版本 state / 目录不可读）：当作没装
          if (alive) setInstalled(false);
        });
    };
    refresh();
    window.addEventListener("workshop-panel-changed", refresh);
    return () => {
      alive = false;
      window.removeEventListener("workshop-panel-changed", refresh);
    };
  }, []);

  return installed;
}

/** 常驻节拍：首次 60 秒，之后每 1 小时（闸门全在后端，前端只管「有更新就提示一句」） */
const PANEL_AUTO_UPDATE_FIRST_MS = 60_000;
const PANEL_AUTO_UPDATE_EVERY_MS = 3_600_000;

/**
 * 面板自动更新的常驻节拍。
 *
 * 为什么前端也要有个定时器：后端没有定时器（design D-09），进程不重启就再也不查 ——
 * 面板是独立产物，新面板发布后用户得重启软件才装得上，那等于没有自动更新。
 *
 * 三道闸（开关 / 面板没装 / 6h TTL）与 in-flight 互斥**全在后端**：这里多调不会重复下载
 * （后端直接回 `checked:false`）。所以这里只管一件事：`updated === true` 时
 * 广播 `workshop-panel-changed` + 交出一句 toast 文案。
 *
 * 失败一律**静默**（`console.warn`）：断网、限流是常态，自动更新不该制造错误弹窗。
 * 但**不吞**：空 catch 会让「自动更新永远不生效」这种 bug 永远查不到。
 *
 * `onUpdated` 走 ref：它每次都可能是新闭包（`App.tsx` 里包了 `t`），进依赖数组
 * 会让定时器被反复重置 —— 那就永远等不到第一次 60 秒。
 */
export function useWorkshopPanelAutoUpdate(onUpdated: (version: string) => void): void {
  const cbRef = useRef(onUpdated);
  cbRef.current = onUpdated;

  useEffect(() => {
    let alive = true;
    let timer: number | undefined;

    const tick = async () => {
      try {
        const out = await source.workshopPanelAutoUpdate();
        if (!alive) return;
        if (out.updated) {
          // 面板窗口已被后端关掉（下次点入口重新加载新资产），依赖它的 UI 跟着刷一次
          notifyWorkshopPanelChanged();
          cbRef.current(out.to ?? "");
        }
      } catch (err) {
        // 静默，但不吞：真异常（命令名写错之类）要能在控制台看见
        console.warn("[workshop] 面板自动更新失败", err);
      } finally {
        if (alive) timer = window.setTimeout(() => void tick(), PANEL_AUTO_UPDATE_EVERY_MS);
      }
    };

    timer = window.setTimeout(() => void tick(), PANEL_AUTO_UPDATE_FIRST_MS);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, []);
}
