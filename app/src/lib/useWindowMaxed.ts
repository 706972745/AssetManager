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
 * 读不到就当作"没最大化"：宁可少抹一次边距，也不要因为一次 IPC 失败把窗口永久画成直角。
 */
import { useEffect, useState } from "react";
import { source } from "../data/source";

export function useWindowMaxed(): boolean {
  const [maxed, setMaxed] = useState(false);

  useEffect(() => {
    let alive = true;
    let raf = 0;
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
    read();
    window.addEventListener("resize", read);
    return () => {
      alive = false;
      cancelAnimationFrame(raf);
      window.removeEventListener("resize", read);
    };
  }, []);

  return maxed;
}
