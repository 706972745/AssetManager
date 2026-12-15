/**
 * 「重置分类数据」三重确认对话框（0.8）。
 *
 * 三步不可合并（施工图 §2.3.1）：
 *   ① 勾选范围（默认最保守：清分类，但不删文件 —— 本来就不删文件）；
 *   ② 预览条数（`am_shelf_maintenance_reset(scope, dry_run=true)` 只算不写）；
 *   ③ 输入确认词「清空」+ 点确认 → 后端**先写备份**再事务内清。
 *
 * 目标：owner 说的「换个素材库，之前的分类数据都不要了」能一键做干净；
 * 但每一步都看得见确切条数与备份路径（INV-07）。
 */
import { useCallback, useEffect, useState } from "react";
import { source } from "../data/source";
import { useT } from "../lib/i18n";
import type { ResetPlan, ResetScope } from "../types";

const DEFAULT_SCOPE: ResetScope = {
  shelves: true,
  shelfGroups: true,
  boardLayout: "idKeys",
  libs: true,
  markers: true,
  tombstones: true,
  thumbCache: false,
};

const CONFIRM_WORD = "清空";

export interface ResetDialogProps {
  open: boolean;
  onClose: () => void;
  onDone?: () => void;
}

export function ResetDialog({ open, onClose, onDone }: ResetDialogProps) {
  const t = useT();
  const [scope, setScope] = useState<ResetScope>(DEFAULT_SCOPE);
  const [plan, setPlan] = useState<ResetPlan | null>(null);
  const [word, setWord] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const preview = useCallback(async (s: ResetScope) => {
    setBusy(true);
    setError(null);
    try {
      setPlan(await source.shelfReset(s, true));
    } catch (e) {
      setError(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    if (open) {
      setWord("");
      void preview(scope);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  if (!open) return null;

  const patch = (p: Partial<ResetScope>) => {
    const next = { ...scope, ...p };
    setScope(next);
    void preview(next);
  };

  const canRun = word.trim() === CONFIRM_WORD && !busy;
  const run = async () => {
    if (!canRun) return;
    setBusy(true);
    setError(null);
    try {
      await source.shelfReset(scope, false);
      onDone?.();
      onClose();
    } catch (e) {
      setError(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  return (
    /* AM081-511：同 PruneDialog —— `dlg-mask` / `dlg-card` 在样式表里零命中，
       必须用 `.dlg-scrim` / `.dlg`，否则没有遮罩也不居中。 */
    <div className="dlg-scrim">
      <div className="dlg" role="dialog" aria-modal="true" aria-label={t("shelf.reset.title")}>
        <h3 className="dlg-title dlg-title-danger">{t("shelf.reset.title")}</h3>
        <p className="dlg-hint">{t("shelf.reset.body")}</p>

        {(
          [
            ["shelves", "shelf.reset.scope.shelves"],
            ["shelfGroups", "shelf.reset.scope.groups"],
            ["libs", "shelf.reset.scope.libs"],
            ["markers", "shelf.reset.scope.markers"],
            ["tombstones", "shelf.reset.scope.tombstones"],
          ] as const
        ).map(([key, label]) => (
          <label className="dlg-row" key={key}>
            <input
              type="checkbox"
              checked={scope[key]}
              onChange={(e) => patch({ [key]: e.target.checked } as Partial<ResetScope>)}
            />
            <span>{t(label)}</span>
          </label>
        ))}

        {plan && (
          <p className="dlg-warn">
            {t("shelf.reset.summary", {
              shelves: plan.shelves,
              items: plan.shelfItems,
              libs: plan.libs,
            })}
          </p>
        )}
        {plan?.backupPath && (
          <p className="dlg-path">{t("shelf.reset.backup", { path: plan.backupPath })}</p>
        )}

        <label className="dlg-row dlg-confirm">
          <span>{t("shelf.reset.confirm")}</span>
          <input
            type="text"
            value={word}
            onChange={(e) => setWord(e.target.value)}
            placeholder={CONFIRM_WORD}
          />
        </label>

        {error && <p className="dlg-error">{error}</p>}

        <div className="dlg-actions">
          <button type="button" className="btn" onClick={onClose} disabled={busy}>
            {t("shelf.reset.cancel")}
          </button>
          <button type="button" className="btn btn-danger" onClick={() => void run()} disabled={!canRun}>
            {t("shelf.reset.run")}
          </button>
        </div>
      </div>
    </div>
  );
}
