import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { motion } from "motion/react";
import type { AutoRule } from "../types";
import { useT, type TKey } from "../lib/i18n";
import { BlinkCaretInput, Icon } from "./ui";
import { springSoft } from "../design/springs";

/**
 * 新建「自动标签」（`kind = 'rule'`，AM081-532）的跟随卡片。
 *
 * 形态复用 `.tag-edit` / `.tag-rule` 这套既有卡片样式（与 TagEdit 一致：点外面/Esc 关、
 * 没有遮罩、出现在点击点附近）。用户必须填**名称 + 至少一个规则条件**：
 * 目录包含 / 扩展名 / 类型 / 最小体积 / 最小长边（对齐后端 `AutoRule` 结构）。
 *
 * 规则为空时前端先拦截（与后端「自动标签的规则不能为空…」同一句），
 * 后端错误（如同名）直接显示在卡片里，不静默失败。
 */

/** 类型筛选项：与 `core/src/model.rs` 的 KIND_* 常量、顶栏 KINDS 的 kinds 逐值一致 */
const RULE_KINDS: { kind: number; labelKey: TKey }[] = [
  { kind: 0, labelKey: "topbar.kind_image" },
  { kind: 1, labelKey: "topbar.kind_video" },
  { kind: 3, labelKey: "topbar.kind_3d" },
  { kind: 4, labelKey: "topbar.kind_doc" },
  { kind: 2, labelKey: "topbar.kind_audio" },
  { kind: 5, labelKey: "topbar.kind_other" },
];

export function RuleCreate({
  x,
  y,
  onCreate,
  onClose,
}: {
  /** 弹出位置（视口坐标：新建按钮的位置） */
  x: number;
  y: number;
  /** 提交创建；抛错时卡片保留并把错误显示出来 */
  onCreate: (name: string, rule: AutoRule) => Promise<void>;
  onClose: () => void;
}) {
  const t = useT();
  const [name, setName] = useState("");
  const [dir, setDir] = useState("");
  const [extText, setExtText] = useState("");
  const [kinds, setKinds] = useState<Set<number>>(new Set());
  const [mbMin, setMbMin] = useState(0);
  const [pxMin, setPxMin] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const boxRef = useRef<HTMLDivElement>(null);

  /* 点外面关（浮层没有遮罩，与 TagEdit 同一手势） */
  useEffect(() => {
    const onDown = (e: MouseEvent) => {
      if (boxRef.current && !boxRef.current.contains(e.target as Node)) onClose();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopImmediatePropagation();
        onClose();
      }
    };
    window.addEventListener("mousedown", onDown, true);
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("mousedown", onDown, true);
      window.removeEventListener("keydown", onKey, true);
    };
  }, [onClose]);

  const [pos, setPos] = useState({ left: x - 212, top: y - 6 });
  useLayoutEffect(() => {
    const el = boxRef.current;
    if (!el) return;
    const w = el.offsetWidth;
    const h = el.offsetHeight;
    setPos({
      left: Math.max(8, Math.min(x - w + 24, window.innerWidth - w - 8)),
      top: Math.max(8, Math.min(y - 6, window.innerHeight - h - 8)),
    });
  }, [x, y, error, kinds, busy]);

  const toggleKind = (k: number) => {
    setKinds((prev) => {
      const next = new Set(prev);
      if (next.has(k)) next.delete(k);
      else next.add(k);
      return next;
    });
  };

  const submit = async () => {
    if (busy) return;
    const nm = name.trim();
    if (!nm) {
      setError(t("tag.rule_need_name"));
      return;
    }
    const ext = extText
      .split(/[,，\s]+/)
      .map((s) => s.trim().toLowerCase().replace(/^\./, ""))
      .filter(Boolean);
    const rule: AutoRule = {
      dir: dir.trim(),
      ext,
      kind: [...kinds].sort((a, b) => a - b),
      sizeMin: mbMin > 0 ? Math.round(mbMin * 1048576) : 0,
      sizeMax: 0,
      pxMin: Math.max(0, Math.round(pxMin) || 0),
      pxMax: 0,
      needDims: false,
    };
    const empty =
      !rule.dir && rule.ext.length === 0 && rule.kind.length === 0 && rule.sizeMin <= 0 && rule.pxMin <= 0;
    if (empty) {
      setError(t("tag.rule_empty_error"));
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await onCreate(nm, rule);
    } catch (e) {
      setError(String((e as Error)?.message ?? e));
      setBusy(false);
    }
  };

  return (
    <motion.div
      ref={boxRef}
      className="tag-edit"
      style={pos}
      role="dialog"
      aria-label={t("tag.create_rule")}
      initial={{ opacity: 0, y: -4, scale: 0.98 }}
      animate={{ opacity: 1, y: 0, scale: 1 }}
      transition={springSoft}
    >
      <div className="tag-edit-head">
        <Icon name="tag" size={12} stroke={1.6} />
        <span>{t("tag.create_rule")}</span>
      </div>

      <div className="tag-edit-label">{t("tag.name")}</div>
      <BlinkCaretInput
        autoFocus
        value={name}
        onChange={setName}
        placeholder={t("tag.rule_name_ph")}
        inputClassName="tag-edit-input"
        ariaLabel={t("tag.rule_name_aria")}
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            void submit();
          }
        }}
      />

      <div className="tag-rule">
        <div className="tag-rule-grid">
          <label>
            <span>{t("tag.rule_dir")}</span>
            <input
              className="mono"
              value={dir}
              placeholder={t("tag.rule_dir_ph")}
              onChange={(e) => setDir(e.target.value)}
            />
          </label>
          <label>
            <span>{t("tag.rule_ext")}</span>
            <input
              className="mono"
              value={extText}
              placeholder="psd, ai, psb"
              onChange={(e) => setExtText(e.target.value)}
            />
          </label>
          <label>
            <span>{t("tag.rule_kind")}</span>
            <div className="tag-edit-groups">
              {RULE_KINDS.map((k) => (
                <button
                  key={k.kind}
                  type="button"
                  className={`tag-chip pick ${kinds.has(k.kind) ? "on" : ""}`}
                  aria-pressed={kinds.has(k.kind)}
                  onClick={() => toggleKind(k.kind)}
                >
                  {t(k.labelKey)}
                </button>
              ))}
            </div>
          </label>
          <label>
            <span>{t("tag.rule_mb")}</span>
            <input
              type="number"
              min={0}
              className="mono"
              value={mbMin}
              onChange={(e) => setMbMin(Number(e.target.value) || 0)}
            />
          </label>
          <label>
            <span>{t("tag.rule_px")}</span>
            <input
              type="number"
              min={0}
              className="mono"
              value={pxMin}
              onChange={(e) => setPxMin(Number(e.target.value) || 0)}
            />
          </label>
        </div>
        {error && (
          <p className="tag-rule-error" role="alert">
            {error}
          </p>
        )}
        <div className="tag-rule-actions">
          <button
            type="button"
            className="btn btn-tiny"
            disabled={busy}
            onClick={() => void submit()}
          >
            {t("tag.rule_submit")}
          </button>
          <button type="button" className="btn btn-tiny" onClick={onClose}>
            {t("app.common.cancel")}
          </button>
        </div>
      </div>

      <p className="tag-edit-hint">{t("tag.hint_rule")}</p>
    </motion.div>
  );
}
