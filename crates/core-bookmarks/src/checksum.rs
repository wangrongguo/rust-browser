//! Chrome 书签文件的 `checksum` 字段：重算与校验。
//!
//! # 算法出处
//!
//! Chromium 的 `components/bookmarks/browser/bookmark_codec.cc`（旧路径
//! `chrome/browser/bookmarks/bookmark_codec.cc`）。Chromium 写书签文件时，
//! 会把整棵树的**字段值**（不是 JSON 文本）喂进一个 MD5 摘要，
//! 结果写成 32 位小写十六进制的 `checksum` 字段。
//!
//! 字节顺序（**顺序不能换**）：
//!
//! - URL 节点：`id` → `name` → 字面量 `"url"` → `url`
//! - 文件夹节点：`id` → `name` → 字面量 `"folder"` → 递归子节点
//!
//! 两个容易踩的坑：
//!
//! 1. **`name` 按 UTF-16LE 计入，不是 UTF-8**。Chromium 里书签名是
//!    `std::u16string`，直接按内存字节喂进摘要（小端机器上即 UTF-16LE）。
//! 2. **根节点自己也参与计算**。`bookmark_bar` / `other` / `synced`
//!    三个根文件夹的 `id`/`name`/`"folder"` 都要先喂进去，再进子节点。
//!
//! 不参与计算的有：`date_added`、`date_modified`、`guid`、`meta_info`、
//! 以及 JSON 本身的空白与键顺序。
//!
//! # 为什么不自己写 MD5
//!
//! 开发文档 §11「禁止自实现密码学」。这里用 RustCrypto 的 `md-5`。
//!
//! # 实测校验
//!
//! 本机真实 Chrome 书签文件（`~/Library/Application Support/Google/Chrome/
//! Default/Bookmarks`）的 `checksum` 字段是
//! `a5addf762c6cb5c929a18f23b9bdc4af`，本模块算出来**逐字节相同**
//! （见 `tests/checksum_matches_real_chrome_file`）。

use md5::{Digest, Md5};

use crate::{BookmarksFile, Node};

/// 节点类型标记字面量（Chromium 里的 `kTypeURL` / `kTypeFolder`）。
const TYPE_URL: &[u8] = b"url";
const TYPE_FOLDER: &[u8] = b"folder";

/// 把 Rust 字符串按 **UTF-16LE** 字节喂进摘要。
///
/// Chromium 侧书签名是 `std::u16string`，摘要吃的是它的原始内存字节。
/// macOS/Windows/x86-64 都是小端，所以等价于 UTF-16LE。
/// 这里显式按小端拼字节，不依赖宿主字节序——摘要算法要跨平台一致。
fn update_utf16le(digest: &mut Md5, s: &str) {
    // 先按 UTF-16 code unit 切，再逐个转小端字节。
    let mut buf = [0u8; 2];
    for unit in s.encode_utf16() {
        buf[0] = (unit & 0xFF) as u8;
        buf[1] = (unit >> 8) as u8;
        digest.update(buf);
    }
}

/// 喂一个 URL 节点。
fn update_url_node(digest: &mut Md5, node: &Node) {
    digest.update(node.id.as_bytes());
    update_utf16le(digest, &node.name);
    digest.update(TYPE_URL);
    if let Some(url) = &node.url {
        digest.update(url.as_bytes());
    }
}

/// 喂一个文件夹节点（并递归它的子节点）。
fn update_folder_node(digest: &mut Md5, node: &Node) {
    digest.update(node.id.as_bytes());
    update_utf16le(digest, &node.name);
    digest.update(TYPE_FOLDER);
    for child in &node.children {
        update_node(digest, child);
    }
}

fn update_node(digest: &mut Md5, node: &Node) {
    if node.is_folder() {
        update_folder_node(digest, node);
    } else {
        update_url_node(digest, node);
    }
}

/// 把 MD5 摘要输出成小写十六进制（32 位）。
///
/// 手动编码而不是靠 `{:x}`：摘要输出类型是 `GenericArray`，
/// 它的 `LowerHex` 实现来自 `generic-array`，不同版本行为不完全一致。
/// 自己转只有 8 行，且不引新依赖。
fn hex32(digest: Md5) -> String {
    let bytes = digest.finalize();
    let mut out = String::with_capacity(32);
    for b in bytes.iter() {
        out.push(char::from_digit((b >> 4) as u32, 16).unwrap_or('0'));
        out.push(char::from_digit((b & 0x0F) as u32, 16).unwrap_or('0'));
    }
    out
}

/// 重算整棵书签树的 checksum。
///
/// 遍历顺序固定为 `bookmark_bar` → `other` → `synced`（Chromium 的
/// `kRootNodeTypes` 顺序），根节点自身先算。
pub fn compute_checksum(file: &BookmarksFile) -> String {
    let mut digest = Md5::new();
    update_node(&mut digest, &file.roots.bookmark_bar);
    update_node(&mut digest, &file.roots.other);
    update_node(&mut digest, &file.roots.synced);
    hex32(digest)
}

/// 把算出来的 checksum 写回文件对象（落盘前调用）。
pub fn apply_checksum(file: &mut BookmarksFile) -> String {
    let sum = compute_checksum(file);
    file.checksum = sum.clone();
    sum
}

/// 校验文件里的 `checksum` 字段与重算结果是否一致。
///
/// 返回 `Ok(())` 表示一致；不一致时给出**双方的值**，便于定位
/// "是文件被外部改过"还是"是我们算错了"。
pub fn verify_checksum(file: &BookmarksFile) -> Result<(), ChecksumMismatch> {
    let computed = compute_checksum(file);
    if computed == file.checksum {
        Ok(())
    } else {
        Err(ChecksumMismatch {
            stored: file.checksum.clone(),
            computed,
        })
    }
}

/// checksum 不一致。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("书签校验和不一致：文件里是 {stored}，重算是 {computed}")]
pub struct ChecksumMismatch {
    /// 文件里存的值（可能是空串——从没算过的文件就是这个）。
    pub stored: String,
    /// 按 Chromium 算法重算的值。
    pub computed: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一棵小树：书签栏下 1 个网址 + 1 个文件夹（文件夹里 1 个网址）。
    fn sample() -> BookmarksFile {
        let raw = r#"{
          "checksum": "",
          "roots": {
            "bookmark_bar": {
              "children": [
                {"date_added":"13300000000000000","guid":"g1","id":"5","name":"Rust","type":"url","url":"https://www.rust-lang.org/"},
                {"children":[
                  {"date_added":"13300000000000001","guid":"g2","id":"7","name":"CEF","type":"url","url":"https://cef-builds.spotifycdn.com/"}
                ],"date_added":"13300000000000002","guid":"g3","id":"6","name":"资料","type":"folder"}
              ],
              "date_added":"0","date_modified":"0","guid":"bookmark_bar","id":"1","name":"书签栏","type":"folder"
            },
            "other": {"children":[],"date_added":"0","date_modified":"0","guid":"other","id":"2","name":"其他书签","type":"folder"},
            "synced": {"children":[],"date_added":"0","date_modified":"0","guid":"synced","id":"3","name":"移动设备书签","type":"folder"}
          },
          "version": 1
        }"#;
        serde_json::from_str(raw).expect("样例 JSON 应可解析")
    }

    #[test]
    fn checksum_is_stable_and_hex32() {
        let file = sample();
        let a = compute_checksum(&file);
        let b = compute_checksum(&file);
        assert_eq!(a, b, "同一棵树两次计算必须一致");
        assert_eq!(a.len(), 32, "MD5 十六进制应为 32 位：{a}");
        assert!(a
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn checksum_changes_when_url_changes() {
        let mut file = sample();
        let before = compute_checksum(&file);
        file.roots.bookmark_bar.children[0].url = Some("https://example.com/".to_string());
        let after = compute_checksum(&file);
        assert_ne!(before, after, "改了 URL 必须改 checksum");
    }

    #[test]
    fn checksum_changes_when_name_changes() {
        // 名字是按 UTF-16LE 计入的，改名必须改 checksum。
        let mut file = sample();
        let before = compute_checksum(&file);
        file.roots.bookmark_bar.children[0].name = "Rust-lang".to_string();
        assert_ne!(before, compute_checksum(&file));
    }

    #[test]
    fn checksum_ignores_dates_and_guid() {
        // date_added / guid 不参与计算（Chromium 就是这么算的）。
        let mut file = sample();
        let before = compute_checksum(&file);
        file.roots.bookmark_bar.children[0].date_added = "99999999999999999".to_string();
        file.roots.bookmark_bar.children[0].guid = "changed".to_string();
        assert_eq!(before, compute_checksum(&file));
    }

    #[test]
    fn non_ascii_name_uses_utf16le() {
        // 中文名的 UTF-16LE 字节与 UTF-8 完全不同：
        // "资" 的 UTF-16LE 是 8D 44，UTF-8 是 E8 B5 84。
        let mut file = sample();
        file.roots.bookmark_bar.children[1].name = "资".to_string();
        let expected = {
            let mut d = Md5::new();
            // 书签栏根
            d.update(b"1");
            update_utf16le(&mut d, "书签栏");
            d.update(TYPE_FOLDER);
            // 书签栏下的两个子节点
            d.update(b"5");
            update_utf16le(&mut d, "Rust");
            d.update(TYPE_URL);
            d.update(b"https://www.rust-lang.org/");
            d.update(b"6");
            update_utf16le(&mut d, "资");
            d.update(TYPE_FOLDER);
            d.update(b"7");
            update_utf16le(&mut d, "CEF");
            d.update(TYPE_URL);
            d.update(b"https://cef-builds.spotifycdn.com/");
            // other 根
            d.update(b"2");
            update_utf16le(&mut d, "其他书签");
            d.update(TYPE_FOLDER);
            // synced 根
            d.update(b"3");
            update_utf16le(&mut d, "移动设备书签");
            d.update(TYPE_FOLDER);
            hex32(d)
        };
        assert_eq!(
            compute_checksum(&file),
            expected,
            "中文名必须按 UTF-16LE 计入"
        );
    }

    #[test]
    fn apply_and_verify_roundtrip() {
        let mut file = sample();
        assert!(verify_checksum(&file).is_err(), "空 checksum 应校验失败");
        apply_checksum(&mut file);
        verify_checksum(&file).expect("重算后应校验通过");
        assert_eq!(file.checksum, compute_checksum(&file));
    }

    #[test]
    fn verify_reports_both_values() {
        let mut file = sample();
        file.checksum = "deadbeef".to_string();
        let err = verify_checksum(&file).expect_err("应失败");
        assert_eq!(err.stored, "deadbeef");
        assert_eq!(err.computed, compute_checksum(&file));
    }

    /// 用**本机真实 Chrome 书签文件**验证算法。
    ///
    /// 文件不存在时跳过（CI 上没有 Chrome）。
    #[test]
    fn checksum_matches_real_chrome_file() {
        let Some(path) = real_chrome_bookmarks_path() else {
            eprintln!("跳过：本机没有 Chrome 书签文件");
            return;
        };
        let raw = std::fs::read_to_string(&path).expect("读 Chrome 书签文件");
        let file: BookmarksFile = serde_json::from_str(&raw).expect("解析 Chrome 书签文件");
        let computed = compute_checksum(&file);
        assert_eq!(
            computed,
            file.checksum,
            "重算 checksum 必须与 Chrome 写入的一致（文件：{}）",
            path.display()
        );
    }

    fn real_chrome_bookmarks_path() -> Option<std::path::PathBuf> {
        let home = std::env::var("HOME").ok()?;
        let p = std::path::PathBuf::from(home)
            .join("Library/Application Support/Google/Chrome/Default/Bookmarks");
        if p.is_file() {
            Some(p)
        } else {
            None
        }
    }
}
