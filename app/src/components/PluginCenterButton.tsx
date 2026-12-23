/**
 * 标题栏的「插件中心」入口（AM-0042 · M3）。
 *
 * **只在面板已安装时渲染**（`useWorkshopPanelInstalled()` 的真相来自后端
 * `am_workshop_panel_status`：prefs 标记 **且** `workshop.html` 真在）—— 没装就
 * 一个 DOM 节点都不留（AC-42-23 就是按 `document.querySelector` 断的）。
 *
 * 悬停只走原生 `title`（不新增 tooltip 样式，统一气泡由全局 `HoverHintHost` 那套管，
 * 见 docs/agent-rules/pitfalls.md）；点了调 `am_workshop_open_panel`，失败在后端给的是
 * 中文人话（未装 / 起不来），这里原样摊进 toast。
 */
import { useState } from "react";
import { source } from "../data/source";
import { activeLocale, useT } from "../lib/i18n";
import { useWorkshopPanelInstalled } from "../lib/useWorkshopPanel";
import { Icon } from "./ui";

export function PluginCenterButton({
  onToast,
}: {
  onToast: (msg: string, err?: boolean, detail?: string) => void;
}) {
  const t = useT();
  const installed = useWorkshopPanelInstalled();
  /** 连点短锁：后端建窗是异步 post 的，双击会连发两次命令 */
  const [busy, setBusy] = useState(false);

  if (!installed) return null;

  const open = async () => {
    if (busy) return;
    setBusy(true);
    try {
      await source.workshopOpenPanel(activeLocale());
    } catch (e) {
      onToast(t("app.toast.pluginCenterOpenFailed"), true, String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <button
      className="tb-action"
      title={t("chrome.pluginCenter")}
      aria-label={t("chrome.pluginCenter")}
      disabled={busy}
      onClick={() => void open()}
    >
      <Icon name="puzzle" size={14} stroke={1.5} />
    </button>
  );
}
