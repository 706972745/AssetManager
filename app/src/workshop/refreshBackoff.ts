/**
 * 兜底刷新的「失败退避」判定 —— 纯函数、零依赖（面板 App 与单测共用）· AM-0051。
 *
 * 为什么要单独一个文件：`App.tsx` 是 `.tsx`，`node --test` 里 import 不了（JSX 不剥类型），
 * 而这段判定恰恰是「一次断网会不会把自动刷新永久打死」的唯一开关，必须有机械断言。
 *
 * 口径与 FontManager 插件中心一致：失败后退避 15 分钟，超时**允许再试一次**
 * （`loadIndex` 开头会清错误，成功即自愈）；成功一次就把失败时间清掉。
 */

/** 失败后多久允许兜底重试一次（15 分钟：够躲过短断网，又不至于等到用户自己发现） */
export const REFRESH_BACKOFF_MS = 15 * 60_000;

/**
 * 这一拍该不该发起兜底刷新。
 *
 * @param now        当前时间（ms，`Date.now()`）
 * @param lastFailAt 上次失败的时间（ms）；`0` = 没失败过，或已经成功过（成功会清零）
 * @param hasError   界面上此刻是否挂着错误条
 * @param backoffMs  失败后要等多久才允许重试
 * @returns  `false` = 跳过这一拍（别把红条刷成噪音）；`true` = 照常拉
 */
export function shouldAutoRefresh(
  now: number,
  lastFailAt: number,
  hasError: boolean,
  backoffMs: number = REFRESH_BACKOFF_MS,
): boolean {
  // 没错误：正常节拍，一拍不落
  if (!hasError) return true;
  // 有错误但没记到时间（理论上不该出现）：保守跳过这一拍，不猜
  if (lastFailAt <= 0) return false;
  // 退避期过了就必须允许重试 —— 这是「不被一次断网永久打死」的那一小步
  return now - lastFailAt >= backoffMs;
}
