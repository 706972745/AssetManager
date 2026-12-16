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
import { useEscLayer } from "../lib/escStack";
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

  /* Esc = **只关这个框**（AM-0018 / OBS-1 / AC-2）：「重置分类数据」框叠在设置面板上时，
     那一下 Esc 由本层消费（`lib/escStack` 的栈顶），设置保持打开、原 section 与滚动位置不变；
     再按一次 Esc 才轮到设置。等价于点「取消」——**即使确认词已经输入了也不调 `run()`**、
     不写库、不触发 `onDone`（`run()` 只由「确认重置」按钮触发，且仍需确认词「清空」）。
     不跟 `busy` 绑：预览还在算时按 Esc 也必须能关，否则表现为"Esc 没反应"。
     确认词输入框聚焦时按 Esc 也走这里（关框优先）；输入法组合态里的那一下 Esc 由
     `lib/escStack` 挡掉，不会把「取消候选词」当成关框。 */
  useEscLayer(open, onClose);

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
