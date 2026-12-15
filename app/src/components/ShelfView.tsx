/**
 * 分类视图（shelf view）：一个分类的成员网格 + 游标分页 + 缺失占位。
 *
 * 设计要点（施工图 §4.1 / §4.2 / §7.3.6）：
 *   · **成员只持一页**：`shelfItemsPage(id, cursor, limit)` 逐页追加，前端绝不取全量数组；
 *     滚到底部附近再拉下一页（keyset 游标 = 上一页最后一条的 seq）；
 *   · **占位留在原位**（不追加到末尾、不重排 Live 项顺序）—— 位置本身有意义；
 *   · **"隐藏缺失项"只过滤渲染**，不改数据、不重排；开关状态存本地偏好；
 *   · 规则型（kind='rule'）后端已在 `am_shelf_items_page` 里转 `RuleQuery::page`，
 *     前端不区分 —— 这里对四种 kind 一视同仁。
 *
 * 四层纪律：本组件不 `invoke`，一切经 `source`。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import {
  fmtCount,
  type Asset,
  type ShelfItem,
  type ShelfKind,
} from "../types";
import { source } from "../data/source";
import { useT } from "../lib/i18n";
import { PlaceholderTile } from "./PlaceholderTile";

/** 一页取多少（与后端 `am_shelf_items_page` 的默认 200 同量级）。 */
const PAGE = 200;
const HIDE_MISSING_KEY = "am.shelf.hideMissing.v1";
const THUMB_PX = 256;

function loadHideMissing(): boolean {
  try {
    return localStorage.getItem(HIDE_MISSING_KEY) === "1";
  } catch {
    return false;
  }
}

function saveHideMissing(v: boolean): void {
  try {
    localStorage.setItem(HIDE_MISSING_KEY, v ? "1" : "0");
  } catch {
    /* 隐私模式写不进去就只对本会话有效 */
  }
}

export interface ShelfViewProps {
  shelfId: number;
  kind: ShelfKind;
  name: string;
  /** 父级的"重载信号"：重算过计数就 +1 → 重新拉第一页，让头部与侧栏同步（AM081-514） */
  refreshKey?: number;
  /** 可选：关闭 / 返回浏览（父级清掉 shelfFilter） */
  onBack?: () => void;
  /** libGone 占位的「重新添加这个库」 */
  onReaddLib?: (item: ShelfItem) => void;
  /** 当前已加载的成员页（含占位）交给父级：分类视图下主列表 `items` 是空的，
      右键菜单 / 中键贴图要靠这份数据把 `data-asset-id` 认回素材（AM081-529）。 */
  onItems?: (items: ShelfItem[]) => void;
}

export function ShelfView({
  shelfId,
  kind,
  name,
  refreshKey = 0,
  onBack,
  onReaddLib,
  onItems,
}: ShelfViewProps) {
  const t = useT();
  const [items, setItems] = useState<ShelfItem[]>([]);
  const [done, setDone] = useState(false);
  const [loading, setLoading] = useState(false);
  const [total, setTotal] = useState(0);
  const [live, setLive] = useState<number | null>(null);
  /** 第一页是否已经回来：**没回来之前不许显示 `0 项`** —— 那会被读成"这一分类是空的"，
      而真相是"还没问后端"（AM081-502：首帧逐字显示 `0 项 · 计数 …`）。 */
  const [loaded, setLoaded] = useState(false);
  const [hideMissing, setHideMissing] = useState(loadHideMissing);
  const [error, setError] = useState<string | null>(null);

  /** 一次只跑一个在途请求（滚动会连发，别把同一页拉两遍） */
  const busy = useRef(false);
  /* 游标 / 是否到底用 **ref** 而不是 state：`onScroll` 可能在"上一页刚 resolve、
     新 state 还没提交"的窗口里被触发（原生 scroll 事件晚于合成事件到达），
     此时闭包里拿到的 `cursor`/`done` 是**旧的** → 会用同一个游标把第二页再取一遍
     （W9 实测：240 项变 280，第二页重复 40 条）。ref 是同步真相，读它就不会重入。 */
  const cursorRef = useRef<number | null>(null);
  /** 规则型（`kind='rule'`）的分页游标是不透明字符串（跨库 keyset），单独存 */
  const ruleCursorRef = useRef<string | null>(null);
  const doneRef = useRef(false);

  const loadMore = useCallback(
    async (reset: boolean) => {
      if (busy.current) return;
      if (!reset && doneRef.current) return; // 读 ref：挡住"晚到的 stale scroll"
      busy.current = true;
      setLoading(true);
      try {
        /* 规则型没有成员表，走 `am_shelf_rule_page`（按规则跨库现算，AM081-532）；
           其余三类走 `am_shelf_items_page`（`shelf_items` 成员 + 三种占位）。 */
        const page =
          kind === "rule"
            ? await source.shelfRulePage(shelfId, reset ? null : ruleCursorRef.current, PAGE)
            : await source.shelfItemsPage(shelfId, reset ? null : cursorRef.current, PAGE);
        setTotal(page.total);
        setLive(page.live);
        setItems((prev) => {
          if (reset) return page.items;
          /* 追加时按 `seq` 去重（seq 是 keyset 游标，天然唯一）：即便后端/网络把同一页
             重复投递，界面也不会出现重复卡。只保留"未加载过的 seq"。 */
          const seen = new Set(prev.map((x) => x.seq));
          const fresh = page.items.filter((x) => !seen.has(x.seq));
          return fresh.length ? [...prev, ...fresh] : prev;
        });
        const more = kind === "rule" ? page.nextRuleCursor ?? null : page.nextCursor;
        if (kind === "rule") {
          ruleCursorRef.current = more as string | null;
          cursorRef.current = null;
        } else {
          cursorRef.current = more as number | null;
          ruleCursorRef.current = null;
        }
        doneRef.current = more == null;
        setDone(more == null);
        setLoaded(true);
        setError(null);
      } catch (e) {
        setError(String((e as Error)?.message ?? e));
      } finally {
        busy.current = false;
        setLoading(false);
      }
    },
    [shelfId, kind]
  );

  // 换分类 → 从头拉第一页；父级重算过计数（`refreshKey` 变）同样重拉 → 头部立刻是新的真数
  useEffect(() => {
    setItems([]);
    setDone(false);
    setTotal(0);
    setLive(null);
    setLoaded(false);
    setError(null);
    cursorRef.current = null;
    ruleCursorRef.current = null;
    doneRef.current = false;
    busy.current = false;
    void loadMore(true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [shelfId, refreshKey, kind]);

  // 把当前已加载的成员页（含后追加的页）同步给父级；卸载时清空，别留旧 gid 的映射
  useEffect(() => {
    onItems?.(items);
  }, [items, onItems]);

  useEffect(() => {
    return () => {
      onItems?.([]);
    };
  }, [onItems]);

  const toggleHide = () => {
    const next = !hideMissing;
    setHideMissing(next);
    saveHideMissing(next);
  };

  /** 从这个分类移除一条（真断开关联，不动文件）。规则型不允许（后端会拒，这里先挡）。 */
  const removeItem = useCallback(
    async (item: ShelfItem) => {
      if (kind === "rule" || item.gid == null) return;
      try {
        await source.shelfItemsRemove(shelfId, [item.gid]);
        // 本地摘掉：占位/正常都从 current 数组里删（不整页重拉）
        setItems((prev) => prev.filter((x) => !(x.seq === item.seq)));
        setTotal((n) => Math.max(0, n - 1));
        /* 只有移掉的这条本来是活着的，live 才减一（占位行不算活着） */
        setLive((n) => (n == null || item.state !== "live" ? n : Math.max(0, n - 1)));
      } catch (e) {
        setError(String((e as Error)?.message ?? e));
      }
    },
    [shelfId, kind]
  );

  // 滚动到底部附近 → 拉下一页（keyset，与页深无关）
  const onScroll = (e: React.UIEvent<HTMLDivElement>) => {
    if (done || loading) return;
    const el = e.currentTarget;
    if (el.scrollTop + el.clientHeight >= el.scrollHeight - 600) void loadMore(false);
  };

  const missing = live == null ? null : Math.max(0, total - live);
  const shown = hideMissing ? items.filter((x) => x.state === "live") : items;
  /* 空态按 kind 用不同文案（"分类"是内部术语；规则型复用标签的口径）。 */
  const emptyTitle =
    kind === "group"
      ? "shelf.view.empty.group"
      : kind === "snap"
        ? "shelf.view.empty.snap"
        : "shelf.view.empty.tag";
  const emptyHint =
    kind === "group"
      ? "shelf.view.empty_hint.group"
      : kind === "snap"
        ? "shelf.view.empty_hint.snap"
        : "shelf.view.empty_hint.tag";

  return (
    <div className="shelf-view">
      <div className="shelf-view-head">
        {onBack && (
          <button type="button" className="shelf-back" onClick={onBack} title={t("shelf.view.back")}>
            ←
          </button>
        )}
        <div className="shelf-view-title">{name}</div>
        <div className="shelf-view-count">
          {/* 三态：没加载完 → 只说"计数 …"（不能先说 0 项）；加载完 → 真数 + 缺几张 / 计数未知 */}
          {!loaded ? (
            t("shelf.view.live_unknown")
          ) : (
            <>
              {t("shelf.view.count", { count: fmtCount(total) })}
              {live == null
                ? ` · ${t("shelf.view.live_unknown")}`
                : missing != null && missing > 0
                  ? ` · ${t("shelf.view.count_missing", { count: fmtCount(missing) })}`
                  : ""}
            </>
          )}
        </div>
        <label className="shelf-hide-toggle">
          <input type="checkbox" checked={hideMissing} onChange={toggleHide} />
          <span>{t("shelf.view.hide_missing")}</span>
        </label>
      </div>

      {error && <div className="shelf-view-error">{error}</div>}

      {shown.length === 0 && !loading && !error ? (
        <div className="shelf-view-empty">
          <div className="shelf-view-empty-title">{t(emptyTitle)}</div>
          <div className="shelf-view-empty-hint">{t(emptyHint)}</div>
        </div>
      ) : (
        <div className="shelf-grid" onScroll={onScroll}>
          {shown.map((it) =>
            it.state === "live" && it.gid != null ? (
              <LiveTile key={it.seq} item={it} />
            ) : (
              <PlaceholderTile
                key={it.seq}
                item={it}
                onRemove={kind === "rule" ? undefined : removeItem}
                onReaddLib={onReaddLib}
              />
            )
          )}
          {loading && <div className="shelf-grid-loading">{t("shelf.view.loading")}</div>}
          {done && shown.length > 0 && (
            <div className="shelf-grid-done">{t("shelf.view.end")}</div>
          )}
        </div>
      )}
    </div>
  );
}

/** 一张正常的 Live 卡（缩略图走 `thumb://`，字节不过 IPC）。 */
function LiveTile({ item }: { item: ShelfItem }) {
  // `source.thumb` 目前只读 id / mtime，但**不要把缺字段的壳强转成 Asset**：
  // 预览用的 mock 实现要读 `name`（mock.ts 的 svgThumb），缺了会当场 TypeError
  // 并把整棵 React 树带崩（0.8 实机验收踩到）。这里把 ShelfItem 有的字段都带上。
  const shell = {
    id: item.gid ?? 0,
    mtime: item.mtime,
    name: item.name,
    ext: item.ext,
    size: item.size,
    width: item.w,
    height: item.h,
  } as unknown as Asset;
  const src = source.thumb(shell, THUMB_PX);
  return (
    /* `data-asset-id`：全局右键 / 中键都靠它识别「点的是哪张素材」（AM081-529：
       没有它时右键快照/分组活瓦片落到页面级菜单，活成员无法单张移出）。 */
    <div className="tile" data-asset-id={item.gid ?? undefined} title={item.name}>
      <img className="tile-img" src={src} alt={item.name} loading="lazy" draggable={false} />
      <div className="tile-name">{item.name}</div>
    </div>
  );
}
