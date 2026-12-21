/**
 * 分类视图头部（分组 / 快照 / 标签 / 规则）。
 *
 * 0.8 分类内容现在统一交给主界面 `AssetView` 渲染（同一套网格 / 瀑布流 / 档位 / 选择 /
 * 框选 / 右键 / 拖拽 / 灯箱 / 详情 / 批量条），这里只留头部：返回、名称、计数、
 * 「隐藏缺失项」。缺失占位卡由 `AssetView` 按位置穿插渲染（`PlaceholderTile`）。
 *
 * 四层纪律：本组件不 `invoke`，一切经 props。
 */
import { fmtCount, type ShelfKind } from "../types";
import { useT } from "../lib/i18n";

export const HIDE_MISSING_KEY = "am.shelf.hideMissing.v1";

export function loadHideMissing(): boolean {
  try {
    return localStorage.getItem(HIDE_MISSING_KEY) === "1";
  } catch {
    return false;
  }
}

export function saveHideMissing(v: boolean): void {
  try {
    localStorage.setItem(HIDE_MISSING_KEY, v ? "1" : "0");
  } catch {
    /* 隐私模式写不进去就只对本会话有效 */
  }
}

export interface ShelfHeadProps {
  kind: ShelfKind;
  name: string;
  /** 第一页是否已经回来：**没回来之前不许显示 `0 项`**（AM081-502）。 */
  loaded: boolean;
  total: number;
  /** null = 计数未知 / 脏（显示「计数 …」）。 */
  live: number | null;
  hideMissing: boolean;
  onToggleHideMissing: () => void;
  /** 是否显示「隐藏缺失项」开关：筛选/排序态只列活素材、没有占位卡，传 false 隐藏（AM-0031） */
  showHideMissing?: boolean;
  /** 关闭 / 返回浏览（父级清掉分类筛选） */
  onBack?: () => void;
  /** 拉页失败时的错误文案（贴在头部下方一条） */
  error?: string | null;
}

export function ShelfHead({
  name,
  loaded,
  total,
  live,
  hideMissing,
  onToggleHideMissing,
  showHideMissing = true,
  onBack,
  error,
}: ShelfHeadProps) {
  const t = useT();
  const missing = live == null ? null : Math.max(0, total - live);
  return (
    <>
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
        {showHideMissing && (
          <label className="shelf-hide-toggle">
            <input type="checkbox" checked={hideMissing} onChange={onToggleHideMissing} />
            <span>{t("shelf.view.hide_missing")}</span>
          </label>
        )}
      </div>
      {error && <div className="shelf-view-error">{error}</div>}
    </>
  );
}
