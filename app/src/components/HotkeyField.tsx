import { useEffect, useRef, useState } from "react";
import { useEscLayer } from "../lib/escStack";
import { accelOf } from "../lib/hotkeys";
import { useT } from "../lib/i18n";

/**
 * 系统级快捷键的录制框。
 *
 * 点一下进入"按下组合键…"，按下什么就记什么；Esc 放弃、Backspace 清空。
 * 为什么不给下拉框选：快捷键是"手上习惯"，用户按一遍比在几百项里找一个快得多
 * （果核看图也是这个做法）。
 */
export function HotkeyField({
  value,
  onChange,
  placeholder,
}: {
  value: string;
  onChange: (accel: string) => void;
  placeholder?: string;
}) {
  const t = useT();
  const [rec, setRec] = useState(false);
  const box = useRef<HTMLButtonElement>(null);

  /* 录制态作为一层入栈（AM-0018 / OBS-1 / AC-5）：它比设置面板晚入栈，所以按 Esc 时
     是它先吃到 —— **只取消录制**（恢复原键位、不调 `onChange` → 不写 localStorage、
     不调 `hotkeysSet`），设置保持打开；再按一次 Esc 才轮到设置。 */
  useEscLayer(rec, () => setRec(false));

  useEffect(() => {
    if (!rec) return;
    const onKey = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
      if (e.key === "Escape") {
        /* 本地兜底：正常情况下这一下 Esc 已被 `lib/escStack` 的栈顶拿走（本监听根本不会
           被调到）。留一份是为了「监听注册顺序」极端情况下仍然只退出录制、不吃别的。 */
        setRec(false);
        return;
      }
      if (e.key === "Backspace") {
        onChange("");
        setRec(false);
        return;
      }
      const accel = accelOf(e);
      if (!accel) return; // 只按了修饰键，继续等
      onChange(accel);
      setRec(false);
    };
    // capture：别让 App 的全局快捷键（Ctrl+K / F1）把这次录制抢走
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [rec, onChange]);

  return (
    <button
      ref={box}
      className={`hk-field mono ${rec ? "rec" : ""}`}
      onClick={() => setRec(true)}
      title={t("hotkey.hint")}
    >
      {rec ? t("hotkey.recording") : value || placeholder || t("hotkey.unset")}
    </button>
  );
}
