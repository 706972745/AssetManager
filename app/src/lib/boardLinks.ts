/**
 * 灵感板「关联线」的纯几何库 —— 只算数，不碰渲染。
 *
 * ── 四条前提（改动前先读，写错任何一条都会让线在某个缩放比例下脱框）──────────────
 * ① **一切都在「画布单位」里算**。屏幕坐标只在三个入口换算一次（按下 / 拖动 / 落点），
 *    换算函数就是本文件的 `canvasPoint`，口径与 `Board.tsx` 里标注层的 `annPoint` 完全一致
 *    （都是 `(client - rootRect.left - vp) / vp.k`）。曲线端点、控制柄、箭头长度、命中带宽度
 *    全部是画布单位 —— 所以线会跟图片一起被 `transform: scale()` 缩放，放大后箭头跟着变大。
 *    这也是**不用** `vector-effect: non-scaling-stroke` 的原因：一旦描边不缩放、几何却缩放，
 *    "线变粗而箭头不对"就成了两套口径。
 *
 * ② **本文件可以纸上验算**。里面不许出现 `document` / `window` / React / `invoke` ——
 *    只吃普通对象、只吐普通对象。所有函数都是纯函数：同样的入参永远同样的出参，
 *    没有内部状态、没有缓存（几何每帧从节点现算，节点一动线就跟着动）。
 *
 * ③ **锚点 = (边, 沿边位置 t)**，不是"边中点"。t ∈ [0,1]：0/1 是这条边的两个角、0.5 是中点。
 *    这条是 0.6.x 加"最短连线"时才成立的 —— 只有边中点就**永远画不出角对角**。
 *    `t === null` 表示**这一端由最短点对现算**（默认行为）。
 *
 * ④ **曲线的法线在角点上会转向连线方向**（`normalAt`）。这是"角对角画出来是直线"的来源：
 *    锚在角上时 `P1 / P2` 沿 `P0→P3` 方向外推，四个控制点共线，三次贝塞尔退化成一条直线段。
 *    锚在边的内部时仍然沿外法线，保持"垂直离开 / 垂直进入边框"的观感。
 *
 * 手算用例（改公式前先跑一遍）：
 *
 *   // 用例 A: 左右相对（最普通的一条横线），两端都在边中点
 *   // a={0,0,100,100} A=(r,0.5) → P0=(100,50)，nA=(1,0)
 *   // b={300,0,100,100} B=(l,0.5) → P3=(300,50)，nB=(-1,0)
 *   // L = hypot(300-100, 50-50) = 200 → k = clamp(0.35*200,24,180) = 70
 *   // P1 = (170,50)   P2 = (230,50)   → 共线 → 视觉上是一条直线
 *
 *   // 用例 B: 左下 / 右上两个方块 → 最短点对必是「A 的右上角 ↔ B 的左下角」
 *   // a={0,0,100,100}  b={300,300,100,100}
 *   // 候选最短 = (100,0)-(300,300) 距离 ≈ 360.6（角对角）
 *   // A=fitAnchor→(t,1)，B=fitAnchor→(l,0)；两端都在角上 → 法线都沿连线 → **直线**
 *
 *   // 用例 C: 一端角、一端边中点 → 仍是曲线，但起点顺滑地朝目标方向偏出去
 */
import type { LinkSide } from "../types";

export interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface Pt {
  x: number;
  y: number;
}

/** 一端锚点：挂在哪条边的哪个位置。`t` 已归一到 [0,1]。 */
export interface End {
  side: LinkSide;
  t: number;
}

/** 一条线的存储形态（与 `BoardLink` 的可空字段同构）：`t === null` = 这一端自动。 */
export interface LinkSpec {
  aSide: LinkSide;
  aT: number | null;
  bSide: LinkSide;
  bT: number | null;
}

/** 算完的一条线：路径 + 箭头 + **两端实际落在哪**（自动端由这里算出来，UI 要拿它画端点圆点）。 */
export interface LinkGeom {
  d: string;
  tip: Pt;
  angle: number;
  a: End & { pt: Pt };
  b: End & { pt: Pt };
}

/** 目标侧自动挑选时的**平手**顺序：点正好落在正中（四条边点积全等）时按这个顺序取第一个。
 *  写死顺序而不是"随便取一个"，是为了同一输入永远同一输出 —— 否则节点轻微抖动一下，
 *  线就会在两条等价边之间反复跳。 */
const FACING_ORDER: LinkSide[] = ["r", "l", "b", "t"];

/** 锚点离角多近就算"在角上"（t 的比值）。0.02 在 200px 高的框上约 4px。 */
const CORNER_EPS = 0.02;

/** 判定"点落在某条边上"的容差（画布单位）。 */
const EDGE_EPS = 0.5;

/** 把 `v` 夹在 `[lo, hi]` 之间；`lo > hi` 时以 `lo` 优先（避免算出反向区间） */
function clamp(v: number, lo: number, hi: number): number {
  if (!Number.isFinite(v)) return lo;
  if (v < lo) return lo;
  if (v > hi) return hi;
  return v;
}

/** 某条边的中点（端点永远贴在边框上，不压进节点内部）。
 *  等价于 `sidePoint(b, s, 0.5)` —— 保留这个名字是因为"边中点"仍是最好懂的心智模型。 */
export function sideAnchor(b: Box, s: LinkSide): Pt {
  return sidePoint(b, s, 0.5);
}

/** 边上某个比例位置的点。t 会被夹到 [0,1]（拖动预览时可能算出界）。 */
export function sidePoint(b: Box, s: LinkSide, t: number): Pt {
  const u = clamp(t, 0, 1);
  switch (s) {
    case "l":
      return { x: b.x, y: b.y + b.h * u };
    case "r":
      return { x: b.x + b.w, y: b.y + b.h * u };
    case "t":
      return { x: b.x + b.w * u, y: b.y };
    case "b":
      return { x: b.x + b.w * u, y: b.y + b.h };
    default:
      // 类型上不可达（LinkSide 只有四个值）；运行时兜底成左边，不抛异常打崩拉线
      return { x: b.x, y: b.y + b.h * u };
  }
}

/** 该边的**外法线**单位向量：l=(-1,0) r=(1,0) t=(0,-1) b=(0,1)。
 *  "外"是承重语义 —— 边的内部锚点上，曲线的控制柄沿它外推，线才是"垂直离开 / 垂直进入"边框。 */
export function sideNormal(s: LinkSide): Pt {
  switch (s) {
    case "l":
      return { x: -1, y: 0 };
    case "r":
      return { x: 1, y: 0 };
    case "t":
      return { x: 0, y: -1 };
    case "b":
      return { x: 0, y: 1 };
    default:
      return { x: -1, y: 0 };
  }
}

/**
 * 目标侧自动挑：四条边各算「anchor→pt 的方向」与 `sideNormal` 的点积，取最大。
 * 平手按 `r > l > b > t` 固定优先。
 *
 * 为什么点积不先归一化：`anchor→pt` 已经带了长度信息，归一化反而会把"点离这条边有多远"
 * 抹平成纯角度比较，窄长的框上会挑出别扭的一边。展开后其实就是四个超出量：
 *   点相对框左上角为 (px, py) 时，r→px-w、l→-px、b→py-h、t→-py，
 * 哪个最大就是"点在这条边外侧凸出去最多"的那条边（四条边全负 = 点落在框内，取最不负的）。
 */
export function sideFacing(b: Box, pt: Pt): LinkSide {
  let best: LinkSide = FACING_ORDER[0];
  let bestDot = -Infinity;
  for (const s of FACING_ORDER) {
    const a = sideAnchor(b, s);
    const n = sideNormal(s);
    const dot = (pt.x - a.x) * n.x + (pt.y - a.y) * n.y;
    // 严格大于：平手时保留**先遇到的**那一个，也就是 FACING_ORDER 的优先级
    if (dot > bestDot) {
      bestDot = dot;
      best = s;
    }
  }
  if (!Number.isFinite(bestDot)) return FACING_ORDER[0];
  return best;
}

/**
 * 矩形边界上离 `p` 最近的点。
 *
 * 点在框外：`clamp` 一次就是答案（这就是"垂足"）。
 * 点在框内（含边界）：`clamp` 会原样返回 `p`，必须再推到最近的一条边上 ——
 * 否则锚点会落进节点内部，曲线起点被图片盖住。
 *
 * 平手（正好在中心）时按 左 → 右 → 上 → 下 取第一个，保证同一输入同一输出。
 */
export function closestOnRect(b: Box, p: Pt): Pt {
  const x0 = b.x;
  const y0 = b.y;
  const x1 = b.x + b.w;
  const y1 = b.y + b.h;
  const cx = clamp(p.x, x0, x1);
  const cy = clamp(p.y, y0, y1);
  if (cx !== p.x || cy !== p.y) return { x: cx, y: cy };
  const dL = p.x - x0;
  const dT = p.y - y0;
  const dR = x1 - p.x;
  const dB = y1 - p.y;
  const m = Math.min(dL, dR, dT, dB);
  if (m === dL) return { x: x0, y: p.y };
  if (m === dR) return { x: x1, y: p.y };
  if (m === dT) return { x: p.x, y: y0 };
  return { x: p.x, y: y1 };
}

/** 四个角，顺序固定：左上 / 右上 / 右下 / 左下（平手时的稳定依据） */
function corners(b: Box): Pt[] {
  return [
    { x: b.x, y: b.y },
    { x: b.x + b.w, y: b.y },
    { x: b.x + b.w, y: b.y + b.h },
    { x: b.x, y: b.y + b.h },
  ];
}

/** 四条边的中点。**为什么最短点对里也要有它们**：见 `nearestPair` 的平手规则。 */
function midpoints(b: Box): Pt[] {
  return [
    { x: b.x + b.w / 2, y: b.y },
    { x: b.x + b.w, y: b.y + b.h / 2 },
    { x: b.x + b.w / 2, y: b.y + b.h },
    { x: b.x, y: b.y + b.h / 2 },
  ];
}

/** 点是否落在该盒的角上（容差极小 —— 这里的点都是自己算出来的，不存在测量误差） */
function isCorner(b: Box, p: Pt): boolean {
  const onX = Math.abs(p.x - b.x) < 1e-6 || Math.abs(p.x - (b.x + b.w)) < 1e-6;
  const onY = Math.abs(p.y - b.y) < 1e-6 || Math.abs(p.y - (b.y + b.h)) < 1e-6;
  return onX && onY;
}

/** 两个矩形是否重叠。重叠时"最短连线"没有意义，退化成中心连线。
 *  用严格 `<`：边贴边（`a.x + a.w === b.x`）不算重叠，那种情况正常候选算得出来。 */
function overlaps(a: Box, b: Box): boolean {
  return a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
}

/**
 * 两个矩形之间的**最短点对**（每个端点都在各自边界上）。
 *
 * 为什么只枚举 8 个"角 → 对方边界"的候选就够：两个凸多边形的最近点对，若两端都在边的
 * 内部，则连线必然同时垂直于两条边 —— 那是"两条平行边正对"的情形，此时把端点平移到任意
 * 位置（包括某个角的投影）距离不变，所以候选集里一定有一个同样短的解。于是
 * **顶点-边 + 顶点-顶点** 构成完备候选集。
 *
 * 用户要的"左下角一个方块、右上角一个方块 → 角对角"就是这里挑出来的：
 * (A 的右上角) ↔ (B 的左边最近点 = B 的左下角)。
 *
 * 重叠时（`overlaps`）没有"最近"可言，退化成一端从对方中心往自己边界投 —— 至少
 * 不会算出穿模的怪线。
 */
export function nearestPair(a: Box, b: Box): { pa: Pt; pb: Pt } {
  if (overlaps(a, b)) {
    const ca = { x: a.x + a.w / 2, y: a.y + a.h / 2 };
    const cb = { x: b.x + b.w / 2, y: b.y + b.h / 2 };
    return { pa: closestOnRect(a, cb), pb: closestOnRect(b, ca) };
  }
  let best = Infinity;
  /** 当前最优解里"有多少端落在角上"（0..2）。只在距离平手时用作第二排序键。 */
  let bestCorner = Infinity;
  let pa: Pt = { x: a.x, y: a.y };
  let pb: Pt = { x: b.x, y: b.y };
  const consider = (p: Pt, q: Pt) => {
    const d = Math.hypot(q.x - p.x, q.y - p.y);
    const pen = (isCorner(a, p) ? 1 : 0) + (isCorner(b, q) ? 1 : 0);
    /* 距离差在 1e-6 内算**平手**，此时优先"两端都不在角上"的解。
       为什么必须有这一条：两个等大的方块水平并排时，
       「A 的右上角 → B 的左上角」和「A 的右边中点 → B 的左边中点」**一样长**（都是间距），
       只按距离取最小就会选中前者 —— 线会贴着两框的上边缘水平拉过去，看起来像贴错了边；
       后者才是人预期的"从右边中间连到左边中间"。
       斜着摆的时候角对角是**唯一**最短解，惩罚压不过距离差，所以照样收敛到角对角。 */
    if (d < best - 1e-6 || (Math.abs(d - best) <= 1e-6 && pen < bestCorner)) {
      best = d;
      bestCorner = pen;
      pa = p;
      pb = q;
    }
  };
  /* 候选 = 四角 + 四边中点，各往对方边界上投一次。
     中点不是为了"更短"，而是为了在上面的平手规则里提供一个**不在角上**的等价解。 */
  const probes = (box: Box): Pt[] => [...corners(box), ...midpoints(box)];
  for (const p of probes(a)) consider(p, closestOnRect(b, p));
  for (const q of probes(b)) consider(closestOnRect(a, q), q);
  return { pa, pb };
}

/**
 * 点 → (边, t)。`other` 只用来在**角上**两条边都命中时挑一条：
 * 取外法线与「角 → 对方锚点」方向更同向的那条（也就是线更自然朝出去的那条）。
 *
 * 为什么平手要靠 `other` 而不是固定顺序：同一个角，往右上的线该从上边走、往左下的
 * 该从左边走。固定顺序会让一半的线从角上"拐个直角"再出发。
 */
export function fitAnchor(b: Box, p: Pt, other: Pt): End {
  const x0 = b.x;
  const y0 = b.y;
  const x1 = b.x + b.w;
  const y1 = b.y + b.h;
  const cand: { s: LinkSide; d: number }[] = [
    { s: "l", d: Math.abs(p.x - x0) },
    { s: "r", d: Math.abs(p.x - x1) },
    { s: "t", d: Math.abs(p.y - y0) },
    { s: "b", d: Math.abs(p.y - y1) },
  ];
  const min = Math.min(cand[0].d, cand[1].d, cand[2].d, cand[3].d);
  // 角上会同时命中两条边（距离都是 0）→ 全收，再按朝向挑
  const near = cand.filter((c) => c.d <= min + EDGE_EPS);
  let side = near[0].s;
  if (near.length > 1) {
    let bestDot = -Infinity;
    for (const c of near) {
      const an = sideAnchor(b, c.s);
      const n = sideNormal(c.s);
      const dot = (other.x - an.x) * n.x + (other.y - an.y) * n.y;
      if (dot > bestDot) {
        bestDot = dot;
        side = c.s;
      }
    }
  }
  const t =
    side === "l" || side === "r"
      ? b.h > 0
        ? (p.y - y0) / b.h
        : 0.5
      : b.w > 0
        ? (p.x - x0) / b.w
        : 0.5;
  return { side, t: clamp(t, 0, 1) };
}

/**
 * 锚点处的**出线方向**（单位向量）。
 *
 * 边内部：外法线 —— 线垂直离开边框。
 * 角上：指向对方锚点的方向 —— 于是一端角、一端角的线，`P1/P2` 全落在 `P0P3` 上，
 *       贝塞尔退化成**直线**（这正是"角对角要画直线"的实现方式，不需要第二个渲染分支）。
 *
 * 对方点与当前点重合（退化盒）时回落到外法线，不返回 NaN。
 */
function normalAt(side: LinkSide, t: number, p: Pt, toward: Pt): Pt {
  if (t <= CORNER_EPS || t >= 1 - CORNER_EPS) {
    const dx = toward.x - p.x;
    const dy = toward.y - p.y;
    const len = Math.hypot(dx, dy);
    if (len > 1e-6) return { x: dx / len, y: dy / len };
  }
  return sideNormal(side);
}

/**
 * 四个控制点 —— **本文件里"外推多少"的唯一计算真源**。
 *
 * `linkGeom` 与 `linkBBox` 都从这里取点，所以 `k = clamp(0.35L, 24, 180)` 只写一遍：
 * 将来改外推系数/上限，不可能出现"曲线变胖了但包围盒没跟着变"这种半同步状态
 * （那正是"视口比曲线小、鼓包点不中"的成因）。**不要在别处再算一次 k。**
 */
function curvePoints(
  a: Box,
  ea: End,
  b: Box,
  eb: End
): { p0: Pt; p1: Pt; p2: Pt; p3: Pt } {
  const p0 = sidePoint(a, ea.side, ea.t);
  const p3 = sidePoint(b, eb.side, eb.t);
  const nA = normalAt(ea.side, ea.t, p0, p3);
  const nB = normalAt(eb.side, eb.t, p3, p0);
  const len = Math.hypot(p3.x - p0.x, p3.y - p0.y);
  const k = clamp(0.35 * len, 24, 180);
  return {
    p0,
    p1: { x: p0.x + nA.x * k, y: p0.y + nA.y * k },
    p2: { x: p3.x + nB.x * k, y: p3.y + nB.y * k },
    p3,
  };
}

/**
 * 把存储形态解析成**两端的具体锚点**。
 *
 * 四种组合，唯一的真源就在这里，调用方不许自己再判一遍：
 *   · 两端都自动 → `nearestPair`（全局最短，可能是角对角）
 *   · 只有 a 自动 → a 取「离 b 锚点最近的自身边界点」；b 用钉死的 (side,t)
 *   · 只有 b 自动 → 对称
 *   · 两端都手动 → 各自用钉死的 (side,t)
 *
 * **自动端**用 `fitAnchor` 反推 side/t：锚点可能落在角上，所以"存进去的 side"对自动端
 * 是没有意义的（DB 里那个值是占位）。**手动端**则直接用存的 side/t，不回推 ——
 * 否则用户在角上钉的那一端会被 `fitAnchor` 的"更同向"规则偷偷改到另一条边。
 */
function resolveEnds(a: Box, b: Box, spec: LinkSpec): { ea: End; eb: End } {
  const aAuto = spec.aT == null;
  const bAuto = spec.bT == null;
  let pa: Pt;
  let pb: Pt;
  if (aAuto && bAuto) {
    const pair = nearestPair(a, b);
    pa = pair.pa;
    pb = pair.pb;
  } else if (aAuto) {
    pb = sidePoint(b, spec.bSide, clamp(spec.bT as number, 0, 1));
    pa = closestOnRect(a, pb);
  } else if (bAuto) {
    pa = sidePoint(a, spec.aSide, clamp(spec.aT as number, 0, 1));
    pb = closestOnRect(b, pa);
  } else {
    pa = sidePoint(a, spec.aSide, clamp(spec.aT as number, 0, 1));
    pb = sidePoint(b, spec.bSide, clamp(spec.bT as number, 0, 1));
  }
  const ea: End = aAuto
    ? fitAnchor(a, pa, pb)
    : { side: spec.aSide, t: clamp(spec.aT as number, 0, 1) };
  const eb: End = bAuto
    ? fitAnchor(b, pb, pa)
    : { side: spec.bSide, t: clamp(spec.bT as number, 0, 1) };
  return { ea, eb };
}

/**
 * 一条线的完整几何：`d`（三次贝塞尔）、箭头尖端与朝向、以及**两端实际锚点**。
 *
 * `angle` 取 `atan2(P3 - P2)`，也就是**进入目标时的切线方向** —— 因为 P2 沿目标侧的
 * 出线方向反推，这个角恰好等于该方向的反向，箭头永远正对着目标边框插进去。
 * 调用方画箭头时把箭头本身对齐到 0 再把 `tip` 平移到 `(tip.x, tip.y)` 即可。
 */
export function linkGeom(a: Box, b: Box, spec: LinkSpec): LinkGeom {
  const { ea, eb } = resolveEnds(a, b, spec);
  const { p0, p1, p2, p3 } = curvePoints(a, ea, b, eb);
  const pa = sidePoint(a, ea.side, ea.t);
  const pb = sidePoint(b, eb.side, eb.t);
  return {
    d: `M ${p0.x} ${p0.y} C ${p1.x} ${p1.y} ${p2.x} ${p2.y} ${p3.x} ${p3.y}`,
    tip: p3,
    // P2 == P3 时（k 为 0 才会发生，clamp 下限 24 已排除）atan2(0,0)=0，不会 NaN
    angle: Math.atan2(p3.y - p2.y, p3.x - p2.x),
    a: { side: ea.side, t: ea.t, pt: pa },
    b: { side: eb.side, t: eb.t, pt: pb },
  };
}

/**
 * 曲线的最小包围盒（**含两个控制点**）。返回值与 `Box` 同形，`x/y` 是左上角。
 *
 * 为什么不能只框两个端点锚点：曲线的肚子会鼓出端点盒之外（`P1/P2` 沿出线方向外推 `k`）。
 * 三次贝塞尔有**凸包性质** —— 曲线恒在 `P0..P3` 的凸包里，所以框住 4 个控制点就框住了
 * 整条曲线。画布上那一层的 SVG 视口用它来定尺寸/`viewBox`：视口一旦比曲线小，
 * 鼓出去的那截就变成"看得见（`overflow` 溢出画）但点不中"（命中测试要过视口边界检查）。
 *
 * 注意它**不等于**渲染层的最终视口：调用方还要再补一圈描边/圆点的余量。
 */
export function linkBBox(a: Box, b: Box, spec: LinkSpec): Box {
  const { ea, eb } = resolveEnds(a, b, spec);
  const { p0, p1, p2, p3 } = curvePoints(a, ea, b, eb);
  const x0 = Math.min(p0.x, p1.x, p2.x, p3.x);
  const y0 = Math.min(p0.y, p1.y, p2.y, p3.y);
  const x1 = Math.max(p0.x, p1.x, p2.x, p3.x);
  const y1 = Math.max(p0.y, p1.y, p2.y, p3.y);
  return { x: x0, y: y0, w: x1 - x0, h: y1 - y0 };
}

/**
 * 屏幕坐标 → 画布坐标。
 *
 * `rootRect` 是画布根元素（`.board-canvas` 的父级定位元素）的 `getBoundingClientRect()`，
 * `vp` 是当前的 `{x, y, k}`（平移 + 缩放）。换算顺序与 `Board.tsx` 的 `annPoint` 一致：
 * 先减根元素的屏幕原点，再减平移量，最后除以缩放。
 *
 * 为什么要求调用方传 `rootRect` 而不是自己去 `document.querySelector`：本文件要能纸上验算
 * （见文件头 ②），也为了拉线过程中的每一次 `pointermove` 只读一次 rect、不触发多次布局查询。
 */
export function canvasPoint(
  cx: number,
  cy: number,
  rootRect: { left: number; top: number },
  vp: { x: number; y: number; k: number }
): Pt {
  const left = Number.isFinite(rootRect.left) ? rootRect.left : 0;
  const top = Number.isFinite(rootRect.top) ? rootRect.top : 0;
  const kx = Number.isFinite(vp.x) ? vp.x : 0;
  const ky = Number.isFinite(vp.y) ? vp.y : 0;
  // 缩放为 0 / 负数 / NaN 时兜底成 1：宁可那一瞬间坐标算偏，也不让整条线变成 NaN 消失
  const kk = Number.isFinite(vp.k) && vp.k > 0 ? vp.k : 1;
  return {
    x: (cx - left - kx) / kk,
    y: (cy - top - ky) / kk,
  };
}
