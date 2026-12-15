//! 跨库 id 编码（T28）。
//!
//! 拆库之后，`assets.id` / `dirs.id` / `asset_tags.asset_id` 都只是**库内**的局部 id
//! （每个库文件各自从 1 开始）。但界面上一整套逻辑（多选集合、拖拽、缩略图 URL、
//! 断点续翻的游标）都当 id 是全局唯一的。
//!
//! 解决方案：对外只暴露 `gid = (lib_id << 40) | local_id`。
//! - 库内 id 实际远小于 2^40（1 万亿），永远不会溢出到库号那一段；
//! - 前端 JS 的 number 精确到 2^53，3 个库也只有 3.3e12，安全；
//! - **前端一行都不用改**：它拿到的还是"一个大整数 id"。
//!
//! 为什么是 40 位而不是 32 位：局部 id 会随扫描一直涨（一百万个素材很正常），
//! 32 位（42 亿）现在还够，但没必要给自己留一个十年后才会撞上的天花板。

/// 局部 id 占的位数
pub const LIB_SHIFT: u32 = 40;
/// 局部 id 的掩码
pub const LOCAL_MASK: i64 = (1i64 << LIB_SHIFT) - 1;

#[inline]
pub fn gid(lib: i64, local: i64) -> i64 {
    (lib << LIB_SHIFT) | (local & LOCAL_MASK)
}

#[inline]
pub fn ungid(g: i64) -> (i64, i64) {
    (g >> LIB_SHIFT, g & LOCAL_MASK)
}

#[inline]
pub fn lib_of(g: i64) -> i64 {
    g >> LIB_SHIFT
}

/// 某库占用的全局 id **闭区间** `[lo, hi]`（两端都含）。
///
/// 用途：把一个库的全部 gid 用一条 `BETWEEN` 圈出来（`shelf_recount` 按库分组、
/// 归档/清空某库的分类数据、以及"这些 gid 属不属于这个库"的校验）。
///
/// `lib_id` 的合法范围是 `0 .. 2^23`（剩下 40 位留给库内 id），所以左移不会溢出。
/// 负数库号是**非法编码**，这里返回空区间 `(0, -1)` 而不是 panic —— 调用方拿它去
/// `BETWEEN` 天然不命中，比在后台任务里炸掉一个线程好。
#[inline]
pub fn gid_range(lib: i64) -> (i64, i64) {
    // 库号可用 63-40 = 23 位（再大左移就溢出 i64 了）。非法库号给空区间。
    if lib < 0 || lib >= (1i64 << (63 - LIB_SHIFT)) {
        return (0, -1);
    }
    let lo = lib << LIB_SHIFT;
    (lo, lo | LOCAL_MASK)
}

/// 这个全局 id 是不是**良构**编码：非负，且库内 id 不为 0。
///
/// 为什么要求库内 id 非 0：SQLite 的 `INTEGER PRIMARY KEY` 从 1 开始发号，
/// 0 从来不指向任何一行。`gid(lib, 0)` 恰好等于 `lib << 40`，与"库号 + 空 id"
/// 无法区分，所以直接判为无效（脏数据 / 前端算出 0 时不至于被当成合法 gid 去查）。
///
/// "在 mask 内"这一条对**非负** i64 恒成立：低 40 位之外的空间正好就是库号，
/// 而 40~62 位构成的库号必然小于 2^23。负数的库号为负（算术右移），直接判无效。
#[inline]
pub fn is_valid_gid(g: i64) -> bool {
    g >= 0 && (g & LOCAL_MASK) != 0
}

/// 把一批全局 id 按库分组：`tag_assets(ids)` 这种"一次给一堆 id"的命令，
/// 拆库后必须按库分别执行（每个库是独立连接）。
pub fn group_by_lib(ids: &[i64]) -> Vec<(i64, Vec<i64>)> {
    let mut out: Vec<(i64, Vec<i64>)> = Vec::new();
    for &g in ids {
        let (lib, local) = ungid(g);
        match out.iter_mut().find(|(l, _)| *l == lib) {
            Some((_, v)) => v.push(local),
            None => out.push((lib, vec![local])),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_grouping() {
        for (lib, local) in [(1, 1), (2, 42), (3, 1_000_000), (1, LOCAL_MASK)] {
            let g = gid(lib, local);
            assert_eq!(ungid(g), (lib, local), "编解码必须一一对应");
            assert_eq!(lib_of(g), lib);
        }
        // 同一库内 gid 的相对大小 == 局部 id 的相对大小（keyset 分页靠这条）
        assert!(gid(1, 5) < gid(1, 6));
        // 不同库：库号大的整体更大
        assert!(gid(1, LOCAL_MASK) < gid(2, 1));

        let groups = group_by_lib(&[gid(1, 1), gid(2, 7), gid(1, 2)]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0], (1, vec![1, 2]));
        assert_eq!(groups[1], (2, vec![7]));
    }

    /// `gid_range` 必须是闭区间：库内 1 和 `LOCAL_MASK` 都在里面，隔壁库一个都不在。
    #[test]
    fn gid_range_boundaries() {
        for lib in [0, 1, 2, 7, 8_388_607] {
            let (lo, hi) = gid_range(lib);
            assert_eq!(lo, gid(lib, 0), "下界 = 库号左移 40 位");
            assert_eq!(hi, gid(lib, LOCAL_MASK), "上界 = 下界 | mask");
            assert!(lo <= hi);
            assert!(gid(lib, 1) >= lo && gid(lib, 1) <= hi, "库内最小合法 id 必须在区间内");
            assert!(gid(lib, LOCAL_MASK) <= hi, "库内最大 id 必须在区间内");
            // 相邻库不能重叠：lib 的上界 < lib+1 的下界（最后一个库号没有下一个）
            if lib + 1 < (1i64 << 23) {
                assert!(hi < gid_range(lib + 1).0, "相邻库的区间不许重叠");
            }
        }
        // 负数 / 越界库号 = 空区间（BETWEEN 永不命中，也不许因为左移溢出变成负数）
        for bad in [-1, -1000, 1i64 << 23, i64::MAX] {
            let (lo, hi) = gid_range(bad);
            assert!(lo > hi, "非法库号必须给出空区间：{bad}");
        }
        // 最大的合法库号还能正常编码
        let (lo, hi) = gid_range((1i64 << 23) - 1);
        assert!(lo > 0 && hi == i64::MAX, "最后一个库号的上界正好是 i64::MAX");
    }

    /// `is_valid_gid` 的三类边界：mask 上界算合法、0 与负数算非法。
    #[test]
    fn is_valid_gid_boundaries() {
        assert!(!is_valid_gid(0), "0 不是合法 gid（库内 id 从 1 开始）");
        assert!(!is_valid_gid(-1));
        assert!(!is_valid_gid(-LOCAL_MASK));
        assert!(!is_valid_gid(-gid(1, 5)));
        assert!(is_valid_gid(1), "库内 id 1 合法");
        assert!(is_valid_gid(LOCAL_MASK), "mask 本身是库 0 的最大库内 id");
        assert!(is_valid_gid(gid(1, 1)));
        assert!(is_valid_gid(gid(1, LOCAL_MASK)));
        assert!(is_valid_gid(gid(8_388_607, 1)));
        // 库内 id 为 0 的编码一律非法：它和"只有库号"无法区分
        for lib in [0, 1, 2] {
            assert!(!is_valid_gid(gid(lib, 0)));
        }
    }
}
