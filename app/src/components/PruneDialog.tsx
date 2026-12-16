/**
 * 「清理无主占位」预览对话框（0.8）。
 *
 * 流程（施工图附录 A5）：**先预览**（`dryRun = true` 只算条数，一个字节都不写），
 * 列出"将删 N 条 / 其中 K 条缺 hash 无法自动认回 / 可恢复 M 条 / 备份路径"，
 * 用户确认后才真删（`dryRun = false`）。
 *
 * 纪律：默认最保守（不碰最近 N 天、不碰 RowGone —— 那更可能是"改名了还没认回来"）；
 * 破坏性动作前备份由后端写 `<data>/backup/shelf-prune-*.json`。
 */
import { useCallback, useEffect, useState } from "react";
import { source } from "../data/source";
import { useEscLayer } from "../lib/escStack";
import { useT } from "../lib/i18n";
import type { PruneOpts, PrunePreview } from "../types";
import { fmtCount } from "../types";

const DEFAULT_OPTS: PruneOpts = {
  includeRecent: false,
  includeRowGone: false,
  dropTombstones: false,
  recentDays: 30,
  dryRun: true,
};

export interface PruneDialogProps {
  open: boolean;
  onClose: () => void;
  /** 真删之后调一次（父级刷新侧栏 / 视图） */
  onDone?: () => void;
}

export function PruneDialog({ open, onClose, onDone }: PruneDialogProps) {
  const t = useT();
  const [opts, setOpts] = useState<PruneOpts>(DEFAULT_OPTS);
  const [preview, setPreview] = useState<PrunePreview | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const refreshPreview = useCallback(async (o: PruneOpts) => {
    setBusy(true);
    setError(null);
    try {
      setPreview(await source.shelfPrunePlaceholders({ ...o, dryRun: true }));
    } catch (e) {
      setError(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    if (open) void refreshPreview(opts);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  /* Esc = **只关这个框**（AM-0018 / OBS-1）：「清理无主占位」框叠在设置面板上时，
     那一下 Esc 由本层消费（`lib/escStack` 的栈顶），设置保持打开、位置不动；
     再按一次 Esc 才轮到设置。等价于点「取消」——不调 `run()`、不写库、不触发 `onDone`。
     注意**不跟 `busy` 绑**：「取消」按钮忙时是禁用的（那是"别打断正在跑的写库"），
     而 Esc 只是"把这一层收起来"，卡片 AC-1 要求"按一次 Esc 就只关框" ——
     预览还在跑（大库要一会儿）时按 Esc 也必须能关，否则表现为"Esc 没反应"。 */
  useEscLayer(open, onClose);

  if (!open) return null;

  const patch = (p: Partial<PruneOpts>) => {
    const next = { ...opts, ...p };
    setOpts(next);
    void refreshPreview(next);
  };

  const run = async () => {
    setBusy(true);
    setError(null);
    try {
      await source.shelfPrunePlaceholders({ ...opts, dryRun: false });
      onDone?.();
      onClose();
    } catch (e) {
      setError(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  return (
    /* AM081-511：类是 `.dlg-scrim` / `.dlg`（`app.css:2682/2692`）。
       以前写的 `dlg-mask` / `dlg-card` **在样式表里零命中** → 没有遮罩、不居中、
       渲染成页面底部的满宽流式块（左侧被窗口裁掉、上半截被设置面板压住）。 */
    <div className="dlg-scrim">
      <div className="dlg" role="dialog" aria-modal="true" aria-label={t("shelf.prune.title")}>
        <h3 className="dlg-title">{t("shelf.prune.title")}</h3>
        {/* 预览没回来之前不许写 `0 条`：那是把"还没数"说成"一条都不用清"（AM081-503）。 */}
        <p className="dlg-hint">{t("shelf.prune.body", { total: fmtCount(preview?.total) })}</p>

        <label className="dlg-row">
          <input
            type="checkbox"
            checked={opts.includeRowGone}
            onChange={(e) => patch({ includeRowGone: e.target.checked })}
          />
          <span>{t("shelf.prune.include_row_gone")}</span>
        </label>
        <label className="dlg-row">
          <input
            type="checkbox"
            checked={opts.includeRecent}
            onChange={(e) => patch({ includeRecent: e.target.checked })}
          />
          <span>{t("shelf.prune.include_recent", { days: opts.recentDays })}</span>
        </label>

        {preview && (
          <ul className="dlg-list">
            <li>{t("shelf.prune.by_state", {
              libGone: preview.byState.libGone ?? 0,
              rowGone: preview.byState.rowGone ?? 0,
              fileGone: preview.byState.fileGone ?? 0,
            })}</li>
            <li className="dlg-warn">{t("shelf.prune.nohash", { count: preview.noHash })}</li>
            <li>{t("shelf.prune.recoverable", { count: preview.recoverable })}</li>
            <li>{t("shelf.prune.undo")}</li>
            {preview.backupPath && (
              <li className="dlg-path">{t("shelf.prune.backup", { path: preview.backupPath })}</li>
            )}
          </ul>
        )}

        {error && <p className="dlg-error">{error}</p>}

        <div className="dlg-actions">
          <button type="button" className="btn" onClick={onClose} disabled={busy}>
            {t("shelf.prune.cancel")}
          </button>
          <button
            type="button"
            className="btn btn-danger"
            onClick={() => void run()}
            disabled={busy || (preview?.total ?? 0) === 0}
          >
            {t("shelf.prune.run", { count: fmtCount(preview?.total) })}
          </button>
        </div>
      </div>
    </div>
  );
}
