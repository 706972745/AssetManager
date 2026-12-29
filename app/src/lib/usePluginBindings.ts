/**
 * `useSyncExternalStore` 订阅插件绑定快照（AM-0055）。
 *
 * 单独成文件：`pluginBindings.ts` 保持无 React 依赖，方便 `node --test` 直接跑纯逻辑；
 * 组件读绑定表（可预览判定 / 灯箱路由 / 热键）时调这个 hook 就会在 `plugins:changed`
 * 重拉绑定后自动重渲染。
 */
import { useSyncExternalStore } from "react";
import type { PluginBindingsMap } from "../types";
import { getPluginBindings, subscribePluginBindings } from "./pluginBindings";

export function usePluginBindings(): PluginBindingsMap {
  return useSyncExternalStore(subscribePluginBindings, getPluginBindings, getPluginBindings);
}
