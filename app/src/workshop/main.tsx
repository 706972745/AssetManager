/**
 * 插件中心面板入口（AM-0042 · M3；**独立 vite 入口，不进主 bundle**）。
 *
 * 面板是主程序装到 `<data>/workshop/` 的独立产物：主程序开窗时用查询参数下发
 * 一次性会话 key、界面语言与主题（`?k=…&lang=zh-CN&theme=dark`）。
 *
 * 这里做三件只做一次的事：① 认 `?lang=`（不传 / 不认识 → 跟浏览器语言）；
 * ② 认 `?theme=`（只可能是 `dark` / `light`，**未传默认 dark**）写 `html[data-theme]`；
 * ③ 挂 React 根。
 */
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { WorkshopPanel } from "./App";
import { detectPanelLocale, isPanelLocale, setPanelLocale } from "./i18n";
import "./panel.css";

const params = new URLSearchParams(location.search);

const langParam = params.get("lang");
const locale = isPanelLocale(langParam) ? langParam : detectPanelLocale();
setPanelLocale(locale);

/* 主题只认 `light`，其余（`dark` / 没传 / 脏值）一律深色 —— 与 panel.css 的默认块一致。
   主程序后端 `ui_theme()` 只会给出 `dark` / `light`（design §8 第 15 条）。 */
const theme = params.get("theme") === "light" ? "light" : "dark";
document.documentElement.dataset.theme = theme;
document.documentElement.lang = locale;

const root = document.getElementById("root");
if (!root) throw new Error("找不到 #root 容器");

createRoot(root).render(
  <StrictMode>
    <WorkshopPanel />
  </StrictMode>,
);
