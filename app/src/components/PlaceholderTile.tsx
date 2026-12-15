/**
 * 缺失占位卡（0.8 分类）。
 *
 * 一条 `shelf_items` 行还在，但它指向的素材现在解析不到。**永不显示空白 / 裂图**：
 * 灰底 + 后缀徽标 + 最后已知名 + 三种原因各不同的一句文案（为什么三种分开，见
 * 施工图 §4.2.1：不同原因给的"自救动作"不同）。
 *
 *   · libGone  → 「原属 X（已移除）」+ 「重新添加这个库」按钮
 *   · rowGone  → 「已不在索引中（可能被改名或移走）」
 *   · fileGone → 「文件找不到（硬盘可能没插）」
 *
 * 这个组件只做展示，不接任何 `invoke`（四层纪律）；动作都通过 props 回调交给上层。
 */
import { badge, fmtSize, type ShelfItem } from "../types";
import { useT } from "../lib/i18n";

export interface PlaceholderTileProps {
  item: ShelfItem;
  /** 点了「从这个分类移除」（真断开关联，不动文件） */
  onRemove?: (item: ShelfItem) => void;
  /** libGone 的「重新添加这个库」（换成打开"添加库"流程） */
  onReaddLib?: (item: ShelfItem) => void;
}

/** 三种原因各一句（key 都在 locales 里，缺了会回落英文，不会空白）。 */
function reasonKey(
  item: ShelfItem,
): "shelf.ph.libGone" | "shelf.ph.rowGone" | "shelf.ph.fileGone" {
  switch (item.state) {
    case "libGone":
      return "shelf.ph.libGone";
    case "rowGone":
      return "shelf.ph.rowGone";
    case "fileGone":
      return "shelf.ph.fileGone";
    default:
      return "shelf.ph.fileGone";
  }
}

export function PlaceholderTile({ item, onRemove, onReaddLib }: PlaceholderTileProps) {
  const t = useT();
  const name = item.name || t("shelf.ph.unknown");
  return (
    <div className="tile tile-ph" data-state={item.state} title={name}>
      {/* 灰底 + 后缀徽标：没有缩略图也一眼能认出"这里原本有一张什么格式的" */}
      <div className="tile-ph-body">
        <span className="tile-ph-badge">{badge(item.ext)}</span>
        {item.size > 0 && <span className="tile-ph-size">{fmtSize(item.size)}</span>}
      </div>
      <div className="tile-ph-meta">
        <div className="tile-ph-name">{name}</div>
        <div className="tile-ph-reason">{t(reasonKey(item))}</div>
      </div>
      <div className="tile-ph-actions">
        {item.state === "libGone" && onReaddLib && (
          <button
            type="button"
            className="tile-ph-btn"
            onClick={() => onReaddLib(item)}
          >
            {t("shelf.ph.readd")}
          </button>
        )}
        {onRemove && (
          <button type="button" className="tile-ph-btn" onClick={() => onRemove(item)}>
            {t("shelf.ph.remove")}
          </button>
        )}
      </div>
    </div>
  );
}
