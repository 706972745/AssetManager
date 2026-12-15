//! 内容哈希的十六进制编解码 + 按路径算哈希。
//!
//! 这个模块是 0.8 从 `snapshot.rs` 拆出来的：那边原来的"快照"整套实现（条目身份
//! 认哈希、导出 v1 清单、按哈希对账）已随旧分类模型一起删除，但下面这三个函数
//! 是**通用的字节工具**，被 `carry` / `shelf` / `shelf_recount` 继续用着：
//!
//! - [`hex`]：`&[u8]` → 32 位小写十六进制（`shelf_items.hash` 那一列的格式）；
//! - [`unhex`]：反向，脏值给 `None`（库是外部可编辑的，不许 panic）；
//! - [`hash_path`]：按路径流式算一遍 xxh3-128（大文件不进内存）。

use std::path::Path;

use crate::dupes;

/// 字节 → 32 位小写十六进制（xxh3-128 → 观感上的"内容指纹"）。
pub fn hex(hash: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(hash.len() * 2);
    for b in hash {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// 32 位十六进制 → 16 字节。长度不对 / 有非十六进制字符一律 `None`。
///
/// 只认 32 位：这一列的写入口径只有一个（[`hex`] 处理 xxh3-128 的 16 字节），
/// 收宽了口径就会有"半截哈希"混进成员表，之后按哈希对账永远对不上。
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() != 32 || b.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(16);
    for i in (0..b.len()).step_by(2) {
        let h = (b[i] as char).to_digit(16)?;
        let l = (b[i + 1] as char).to_digit(16)?;
        out.push((h * 16 + l) as u8);
    }
    Some(out)
}

/// 算一张文件的内容哈希（大文件流式读，不整块进内存）。
pub fn hash_path(path: &Path) -> Result<Vec<u8>, String> {
    dupes::hash_file(path).map_err(|e| format!("读不了 {}：{e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip_and_validate() {
        let b = vec![0x00, 0x12, 0xab, 0xff, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let s = hex(&b);
        assert_eq!(s.len(), 32);
        assert_eq!(unhex(&s).unwrap(), b);
        assert!(unhex("zz").is_none());
        assert!(unhex(&s[..30]).is_none());
        // 大写十六进制进来也必须认（导出文件可能被手工改过）
        assert_eq!(unhex(&s.to_uppercase()).unwrap(), b);
    }
}
