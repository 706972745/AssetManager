import { useCallback, useEffect, useRef, useState } from "react";
import { onAppEvent, source } from "../data/source";
import type { SnipDelivered } from "../types";
import { Icon } from "./ui";
import { useT } from "../lib/i18n";

/**
 * 截图交付回执条（AM-0003）。
 *
 * 只做**一件**事：截图「加到灵感板」这条**新**去向完成之后，在主窗底部摆一条非模态回执。
 * 四条老去向（复制 / 保存到截图库 / 另存为 / 贴到桌面）的反馈**一个字都不改** ——
 * 它们继续走现有的 toast，本组件对它们完全不响应（`action !== "board"` 直接丢）。
 *
 * 为什么要有它：`board` 这条是"落盘 + 后台挂载"两段，覆盖层关得比挂载早，
 * 用户在界面上**没有任何别的途径**知道"到底进板了没有"。失败时更必须说话 ——
 * 图已经在盘上了，不说清路径用户既不知道图在哪、也不敢重截（INV-01 / AC-15）。
 *
 * 三条硬约束：
 * 1. **不抢焦点**：纯 passive 渲染，没有 input、没有 autoFocus、不调 `window.focus()`；
 * 2. **非模态**：不遮内容（贴在内容区底部上方）、不拦鼠标事件以外的东西，到点自己淡出；
 * 3. **只认发给主窗的**：Tauri 2 的 `emit` 是广播口径（坑 #91 实测：`emit_to` 也挡不住
 *    JS 侧默认 `{kind:'Any'}` 的监听），所以按载荷里的 `target === "main"` 过滤。
 */

/** 一条回执在屏幕上待多久（ms）。到点自动淡出 —— 图已经在板上了，不需要用户确认。 */
const HOLD_MS = 6000;
/** 最多同时摆几条：连交付 3 张不该把屏幕堆满 */
const MAX_ITEMS = 3;

interface Row extends SnipDelivered {
  /** 本地自增 id：同一次运行里两条内容完全相同的事件也要能分别 dismiss */
  uid: number;
  /** `thumb://` 地址（INV-02：回执里只放缩略图，绝不拿它代表尺寸/格式） */
  thumb: string;
}

/**
 * 板 key → 把那块板亮出来（已经是开着的就走"聚焦已有窗"那条既有路径）。
 *
 * 为什么不新增一条"聚焦某块板"的命令：三种板各有既有的 open 命令
 * （`am_board_open` / `am_coll_open` / `am_snapshot_open`），它们的去重分支就是
 * "同一块板已开着 → unminimize + show + setFocus"。key 前缀已经能判出是哪一种，
 * 再开一条命令纯属给未来留口子（L-07）。
 */
function revealBoard(key: string | undefined): void {
  if (!key) return;
  if (key.startsWith("tag:")) {
    void source.boardOpen(key.slice(4)).catch(() => {});
    return;
  }
  if (key.startsWith("coll:")) {
    void source.collOpen(Number(key.slice(5))).catch(() => {});
    return;
  }
  if (key.startsWith("snap:")) {
    void source.snapshotOpen(Number(key.slice(5))).catch(() => {});
  }
}

export function SnipReceipt() {
  const t = useT();
  const [rows, setRows] = useState<Row[]>([]);
  const uid = useRef(0);
  /* 每条一个定时器：dismiss 时要能把它清掉，否则用户手动关掉 2 秒后
     定时器还会再 dismiss 一次（无害但会让"淡出动画重播"）。 */
  const timers = useRef<Map<number, number>>(new Map());

  const dismiss = useCallback((id: number) => {
    const h = timers.current.get(id);
    if (h !== undefined) {
      window.clearTimeout(h);
      timers.current.delete(id);
    }
    setRows((old) => old.filter((r) => r.uid !== id));
  }, []);

  const push = useCallback(
    (d: SnipDelivered) => {
      /* 只做 `board` 这一条新去向，且只认"发给主窗"的（D-6 / AC-11）。
         老四条去向根本不发这个事件，这里再加一道判据是为了防止将来有人复用事件名。 */
      if (!d || d.action !== "board" || d.target !== "main") return;
      const id = ++uid.current;
      setRows((old) => [...old, { ...d, uid: id, thumb: "" }].slice(-MAX_ITEMS));
      const h = window.setTimeout(() => dismiss(id), HOLD_MS);
      timers.current.set(id, h);
      /* 缩略图：拿 gid 换 `thumb://` 地址（**不**直接拼 URL —— mtime 是缓存键，
         缺了它 WebView 会把一次 404 缓存成 immutable，那张图就永远空白）。 */
      if (typeof d.gid === "number") {
        void source
          .assetsByIds([d.gid])
          .then((list) => {
            const a = list[0];
            if (!a) return;
            const url = source.thumb(a, 96);
            setRows((old) => old.map((r) => (r.uid === id ? { ...r, thumb: url } : r)));
          })
          .catch(() => {});
      }
    },
    [dismiss]
  );

  useEffect(() => {
    const off = onAppEvent<SnipDelivered>("snip://delivered", push);
    const map = timers.current;
    return () => {
      off();
      for (const h of map.values()) window.clearTimeout(h);
      map.clear();
    };
  }, [push]);

  if (!rows.length) return null;

  return (
    <div className="snip-receipt" role="status" aria-live="polite">
      {rows.map((r) => (
        <div className={`snip-receipt-row${r.ok ? "" : " bad"}`} key={r.uid}>
          {r.thumb ? (
            <img className="snip-receipt-thumb" src={r.thumb} alt="" draggable={false} />
          ) : (
            <span className="snip-receipt-thumb ph" aria-hidden>
              <Icon name={r.ok ? "image" : "info"} size={14} />
            </span>
          )}
          <div className="snip-receipt-text">
            <b>
              {r.ok
                ? t("receipt.board_ok", { where: r.where })
                : t("receipt.board_fail", { where: r.where })}
            </b>
            {/* 成功时给路径（用户可能想去找这个文件）；失败时给原因 ——
                `message` 由后端拼好，里面一定带路径（AC-15 ①）。 */}
            <span className="mono" title={r.ok ? r.path : (r.message ?? r.path)}>
              {r.ok ? r.path : (r.message ?? r.path)}
            </span>
          </div>
          {r.ok && r.board && (
            <button
              className="btn btn-tiny"
              onClick={() => {
                revealBoard(r.board);
                dismiss(r.uid);
              }}
            >
              {t("receipt.show_in_board")}
            </button>
          )}
          <button
            className="snip-receipt-x"
            onClick={() => dismiss(r.uid)}
            title={t("receipt.dismiss")}
            aria-label={t("receipt.dismiss")}
          >
            <Icon name="close" size={12} />
          </button>
        </div>
      ))}
    </div>
  );
}
