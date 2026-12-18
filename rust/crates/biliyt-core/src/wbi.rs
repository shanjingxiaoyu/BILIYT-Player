//! B 站 WBI 动态签名：对照 `bili_clipboard_dolby.py` 的 `_mixin_key` / `enc_wbi`。
//!
//! Python 原版：
//! ```text
//! mixin = _mixin_key(img_key + sub_key)   # 按置换表取字符，前 32 位
//! params["wts"] = str(int(time.time()))
//! params = dict(sorted(params.items()))
//! 值去掉 !'()* 五个字符
//! qs = urllib.parse.urlencode(params)     # quote_plus
//! w_rid = md5((qs + mixin).encode()).hexdigest()
//! ```
//! Rust 版把 `wts` 做成入参（方便单测与调用方控制时钟），其余语义一致。

use md5::{Digest, Md5};

const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

/// 按置换表重排 `img_key + sub_key` 并取前 32 字符。
/// orig 长度不足时跳过越界下标（Python 原版会 IndexError，这里不 panic）。
pub fn mixin_key(orig: &str) -> String {
    let chars: Vec<char> = orig.chars().collect();
    MIXIN_KEY_ENC_TAB
        .iter()
        .filter_map(|&i| chars.get(i))
        .take(32)
        .collect()
}

/// `urllib.parse.quote_plus` 等价实现：空格→`+`，
/// `[A-Za-z0-9_.-~]` 原样，其余按 UTF-8 字节 `%XX`（大写十六进制）。
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 将有序参数编码为 `urllib.parse.urlencode` 格式的查询串。
pub fn encode_query(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn md5_hex(input: &str) -> String {
    let digest = Md5::digest(input.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// 给参数加 WBI 签名。返回：按 key 排序的参数（值已清洗）+ 末尾追加的 `w_rid`，
/// 顺序与 Python dict 一致。入参里已有的 `wts` 会被覆盖（与原版一致）。
pub fn enc_wbi(
    params: &[(String, String)],
    img_key: &str,
    sub_key: &str,
    wts: i64,
) -> Vec<(String, String)> {
    let mixin = mixin_key(&format!("{img_key}{sub_key}"));

    // 重复 key 后者覆盖（Python dict 语义）
    let mut sorted: Vec<(String, String)> = Vec::new();
    for (k, v) in params.iter().filter(|(k, _)| k != "wts") {
        if let Some(slot) = sorted.iter_mut().find(|(ek, _)| ek == k) {
            slot.1 = v.clone();
        } else {
            sorted.push((k.clone(), v.clone()));
        }
    }
    sorted.push(("wts".to_string(), wts.to_string()));
    sorted.sort_by(|a, b| a.0.cmp(&b.0));

    let cleaned: Vec<(String, String)> = sorted
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                v.chars()
                    .filter(|c| !"!'()*".contains(*c))
                    .collect::<String>(),
            )
        })
        .collect();

    let qs = encode_query(&cleaned);
    let w_rid = md5_hex(&format!("{qs}{mixin}"));

    let mut result = cleaned;
    result.push(("w_rid".to_string(), w_rid));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // 已知答案向量：用 Python hashlib/urllib 独立算出（与 B 站文档示例同组 key）
    const IMG_KEY: &str = "7cd084941338484aae1ad9425b84077c";
    const SUB_KEY: &str = "4932caff0ff746eab6f01bf08b70ac45";

    #[test]
    fn mixin_key_known_vector() {
        assert_eq!(
            mixin_key(&format!("{IMG_KEY}{SUB_KEY}")),
            "ea1db124af3c7062474693fa704f4ff8"
        );
    }

    #[test]
    fn mixin_key_short_input_no_panic() {
        assert_eq!(mixin_key(""), "");
        assert!(mixin_key("abc").len() <= 3);
    }

    #[test]
    fn url_encode_quote_plus() {
        assert_eq!(url_encode("a b+c/d~e_f.g-h"), "a+b%2Bc%2Fd~e_f.g-h");
        // 中文按 UTF-8 字节编码（GLM 初稿 c as u8 截断的坑，这里锁死）
        assert_eq!(url_encode("中文"), "%E4%B8%AD%E6%96%87");
    }

    #[test]
    fn enc_wbi_known_vector() {
        let params = vec![
            ("foo".to_string(), "114".to_string()),
            ("bar".to_string(), "514".to_string()),
            ("baz".to_string(), "1919810".to_string()),
        ];
        let signed = enc_wbi(&params, IMG_KEY, SUB_KEY, 1702204169);
        assert_eq!(
            signed,
            vec![
                ("bar".to_string(), "514".to_string()),
                ("baz".to_string(), "1919810".to_string()),
                ("foo".to_string(), "114".to_string()),
                ("wts".to_string(), "1702204169".to_string()),
                (
                    "w_rid".to_string(),
                    "6149fdadf571698ca7e6a567265cd0ee".to_string()
                ),
            ]
        );
    }

    #[test]
    fn enc_wbi_strips_special_chars_and_overwrites_wts() {
        let params = vec![
            ("q".to_string(), "a!b'c(d)e*f".to_string()),
            ("wts".to_string(), "1".to_string()),
        ];
        let signed = enc_wbi(&params, IMG_KEY, SUB_KEY, 42);
        assert_eq!(signed[0], ("q".to_string(), "abcdef".to_string()));
        assert_eq!(signed[1], ("wts".to_string(), "42".to_string()));
        assert_eq!(signed.len(), 3);
        assert_eq!(signed[2].0, "w_rid");
        assert_eq!(signed[2].1.len(), 32);
    }

    #[test]
    fn review_duplicate_keys_last_wins_like_dict() {
        let params = vec![
            ("a".to_string(), "1".to_string()),
            ("a".to_string(), "2".to_string()),
        ];
        let signed = enc_wbi(&params, IMG_KEY, SUB_KEY, 42);
        assert_eq!(signed.iter().filter(|(k, _)| k == "a").count(), 1);
        assert_eq!(signed[0], ("a".to_string(), "2".to_string()));
    }
}
