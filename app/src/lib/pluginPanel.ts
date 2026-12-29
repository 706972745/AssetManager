/**
 * 查看窗口插件面板的**一次性事件桥**（AM-0055）。
 *
 * 为什么不能像普通回调那样每次请求时再 `onAppEvent("plugin:panel", …)`：
 * `onAppEvent` 内部是动态 `import("@tauri-apps/api/event")` 再 `listen` —— 注册是**异步**的。
 * 插件在 `invoke("open")` 之后几毫秒内就回 `panel`，如果监听还没挂上，事件直接丢掉，
 * 查看窗口只能干等 12 秒超时（实机 QA 触发过：同一份代码一跑通一跑挂）。
 *
 * 这里：① 监听只装一次，且由 `openPluginPanel` 先 `await` 到装好再发请求；
 * ② 请求登记挂在监听回调之前，秒回也不会漏；③ 超时兜底仍在（12 秒）。
 */
import { source } from "../data/source";
import type { PluginPanelEvent } from "../types";

type Waiter = (ev: PluginPanelEvent) => void;
const waiters = new Map<string, Waiter>();
let bridge: Promise<void> | null = null;

function ensureBridge(): Promise<void> {
  if (!bridge) {
    bridge = import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen<PluginPanelEvent>("plugin:panel", (e) => {
          const ev = e.payload;
          const cb = ev ? waiters.get(ev.requestId) : undefined;
          if (cb) {
            waiters.delete(ev.requestId);
            cb(ev);
          }
        })
      )
      .then(() => undefined)
      .catch(() => undefined);
  }
  return bridge;
}

export const PANEL_TIMEOUT_MS = 12000;

/**
 * 发一次查看请求（`am_plugin_viewer_open`）并等对应 `requestId` 的 `plugin:panel`。
 * 返回的 Promise 一定 resolve（成功带 `url`，失败/超时带 `error`），不会 reject。
 */
export async function openPluginPanel(
  asset: Record<string, unknown>,
  requestId: string,
  timeoutMs = PANEL_TIMEOUT_MS
): Promise<PluginPanelEvent> {
  await ensureBridge();
  return new Promise((resolve) => {
    let settled = false;
    const finish = (ev: PluginPanelEvent) => {
      if (settled) return;
      settled = true;
      waiters.delete(requestId);
      window.clearTimeout(timer);
      resolve(ev);
    };
    // 先登记等待者、再发请求：插件秒回时监听回调一定能找到它
    const timer = window.setTimeout(
      () => finish({ pluginId: "", requestId, error: "timeout" }),
      timeoutMs
    );
    waiters.set(requestId, finish);
    void source
      .pluginViewerOpen(asset, requestId)
      .catch((err: unknown) => finish({ pluginId: "", requestId, error: String(err) }));
  });
}
