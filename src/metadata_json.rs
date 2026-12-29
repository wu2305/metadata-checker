//! 读元数据文件的 JSON。扫描的每个入口都用这一个函数，否则同一个文件会一处读得通、一处读不通。
//!
//! 只放宽两处平台自己接受、严格的 JSON 库拒绝的写法，结果没有歧义：
//!
//! - 文件开头的 UTF-8 BOM，用编辑器另存时常见；
//! - 不成对的代理项转义（截断的表情符号，如 `"\ud83d"`）：浏览器的 `JSON.parse` 接受，
//!   这里换成 U+FFFD，不因为说明文字里的一个残缺字符丢掉整个文件。
//!
//! 其余写坏的内容（多余的逗号、注释、冲突标记、截断）照常报错，不猜原意。

use serde_json::Value;

const BOM: &[u8] = b"\xef\xbb\xbf";

/// 解析元数据文件的内容。
pub(crate) fn parse(content: &[u8]) -> Result<Value, serde_json::Error> {
    let content = content.strip_prefix(BOM).unwrap_or(content);
    serde_json::from_slice(content).or_else(|error| match without_lone_surrogates(content) {
        Some(repaired) => serde_json::from_slice(&repaired),
        None => Err(error),
    })
}

/// 把不成对的代理项转义换成 `\ufffd`；一处也没有时返回 `None`。
fn without_lone_surrogates(content: &[u8]) -> Option<Vec<u8>> {
    let mut repaired: Option<Vec<u8>> = None;
    let mut at = 0;
    while at < content.len() {
        if content[at] != b'\\' {
            at += 1;
            continue;
        }
        let Some(first) = surrogate(content, at) else {
            // `\\` 是一个反斜杠，后面的 `u` 不是转义；其他转义多跳一个字节也无妨
            at += 2;
            continue;
        };
        let is_pair =
            first < 0xDC00 && surrogate(content, at + 6).is_some_and(|second| second >= 0xDC00);
        if is_pair {
            at += 12;
        } else {
            repaired.get_or_insert_with(|| content.to_vec())[at..at + 6]
                .copy_from_slice(b"\\ufffd");
            at += 6;
        }
    }
    repaired
}

/// `at` 处若是代理项的 `\uXXXX` 转义，返回它的值。
fn surrogate(content: &[u8], at: usize) -> Option<u32> {
    let digits = content.get(at..at + 6)?.strip_prefix(b"\\u")?;
    let digits = std::str::from_utf8(digits).ok()?;
    let value = u32::from_str_radix(digits, 16).ok()?;
    (0xD800..0xE000).contains(&value).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::parse;
    use serde_json::json;

    /// 目的：BOM 与残缺的表情符号不能让整个文件读不出来，成对的代理项和普通反斜杠不能被改动。
    #[test]
    fn accepts_what_the_platform_accepts() {
        for (content, expected) in [
            ("\u{feff}{\"a\": 1}", json!({"a": 1})),
            (r#"{"a": "x\ud83d"}"#, json!({"a": "x\u{fffd}"})),
            (r#"{"a": "\ude00\ud83d\ude00"}"#, json!({"a": "\u{fffd}😀"})),
            (r#"{"a": "\ud83d\ud83d\ude00"}"#, json!({"a": "\u{fffd}😀"})),
            (r#"{"a": "\\ud83d\ud83d"}"#, json!({"a": "\\ud83d\u{fffd}"})),
        ] {
            let found = parse(content.as_bytes()).expect(content);
            assert_eq!(found, expected);
        }
    }

    /// 目的：真正写坏的内容仍然是错误，不能被「修」成别的意思。
    #[test]
    fn refuses_broken_content() {
        for content in [
            "",
            "{\"a\": 1,}",
            "// note\n{}",
            "{\"a\": \"\\ud83d\"",
            "\u{feff}\u{feff}{}",
            "{\"a\": \"\\ud8\"}",
        ] {
            assert!(parse(content.as_bytes()).is_err(), "{content}");
        }
    }
}
