/**
 * 「当前窗口是不是已最大化」—— 主窗外壳和板窗根都用它决定要不要抹掉四周的边距/圆角。
 *
 * 为什么不自己在前端记状态：最大化有好几个入口（顶栏按钮、双击标题栏的拖拽区、
 * Win+↑、拖到屏幕顶吸附），前端只知道"我点过按钮"是不够的。
 * 唯一可靠来源是后端（`am_win_maxed` 用 Rust 侧 `Window::is_maximized()`）——
 * 附属窗没有下发 `core:window:allow-is-maximized` 的 ACL，所以只能走自定义命令。
 *
 * 监听 `resize` 就够：最大化 / 还原 / 拖边框都会触发它，除此之外没有第二种改变方式。
 * `rAF` 合并是因为拖窗口边缘时一帧能来好几个 resize，每个都发一次 IPC 是白烧。
 *
 * **`resize` 一次不够（AM081-518）**：点「还原」时 `resize` 可能比 Windows 真正翻转状态更早到，
 * 那一帧读回来还是"最大化"，之后没有补读 → `maxed` 停住，板窗的「置顶」一直灰到重开。
 * 所以三条兜底：
 *   ① `resize` 后再补一次延迟读（250ms，状态肯定翻完了）；
 *   ② `focus` 也读 —— 从别的窗口切回来时状态可能已经变了；
 *   ③ 页面内改窗口状态的地方（`Board.tsx` 的 `winToggleMax()`）之后 dispatch
 *      `am-win-state`，本 hook 立刻重读，不等 resize。
 *
 * 读不到就当作"没最大化"：宁可少抹一次边距，也不要因为一次 IPC 失败把窗口永久画成直角。
 */
import { useEffect, useState } from "react";
import { source } from "../data/source";

export function useWindowMaxed(): boolean {
  const [maxed, setMaxed] = useState(false);

  useEffect(() => {
    let alive = true;
    let raf = 0;
    let late = 0;
    const read = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(() => {
        void source
          .winMaxed()
          .then((v) => {
            if (alive) setMaxed(!!v);
          })
          .catch(() => {});
      });
    };
    /** `resize` 的补读：等窗口状态真的翻完再读一次（250ms 足够，且用户感知不到） */
    const readLate = () => {
      window.clearTimeout(late);
      late = window.setTimeout(read, 250);
    };
    read();
    window.addEventListener("resize", read);
    window.addEventListener("resize", readLate);
    window.addEventListener("focus", read);
    window.addEventListener("am-win-state", read);
    return () => {
      alive = false;
      cancelAnimationFrame(raf);
      window.clearTimeout(late);
      window.removeEventListener("resize", read);
      window.removeEventListener("resize", readLate);
      window.removeEventListener("focus", read);
      window.removeEventListener("am-win-state", read);
    };
  }, []);

  return maxed;
}
