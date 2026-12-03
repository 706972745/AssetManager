# ADR-0006 缩略图字节走 `thumb://` 协议，不走 IPC

- **状态**：active
- **决策人**：架构决策（归档 §6 D6）
- **决策时间**：历史决策
- **依据来源**：`docs/archive/WORKLOG.md` §6 D6
- **影响面**：缩略图取图方式、内存、滚动流畅度

## 背景

Tauri 的 IPC 会把 `Vec<u8>` 序列化成 JSON 数字数组。一张 5MB 的图能膨胀成约 20MB 文本，再在前端反序列化——足够把列表卡死。

## 决策

注册自定义 URI scheme `thumb`（Windows 上落成 `http://thumb.localhost/<id>?px=<档位>`），由 WebView 直接取字节，带 `immutable` 缓存头让 WebView 再缓一层。

## 后果

**正面**
- 取图零 IPC 成本；浏览器缓存机制天然参与（这是 WebView2 的长处）。
- 前端 `<img src>` 就能用，不需要自定义载图组件。

**负面 / 必须记住的坑**
- **404 必须带 `Cache-Control: no-store`**：否则 WebView 把 404 当 immutable 存盘，缩略图变「永久空白」，只能删缓存才好。
- URL 里应带随内容变化的参数（如 `&r=<mtime>`），否则失败记录会被缓存。
- 档位像素上限必须与实际档位匹配，**静默 clamp 会导致「高档位永远不生成」而没有任何报错**。

## 反悔代价

**低**（换传输方式即可），但换回 IPC 就等于接受内存爆炸。

## 验证方式

- （A）`grep -rn "thumb://" app/src core/src src-tauri/src`，取图应全走协议；`source.ts` 里不得有返回图片字节的命令。
- （B）WebView 网络面板/`curl` 一次 `thumb` URL，响应 `Content-Type` 应为图片类型；不存在的 id 返回 404 且响应头含 `no-store`。
- （B）删一张缩略图缓存 → 重新打开列表 → 该图应重新生成并显示（不出现永久空白）。
