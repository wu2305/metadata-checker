//! 看板 / 报表表达式的词法与名称提取。
//!
//! 只回答「这条表达式写到了哪些名称」，不求值、不校验语法：遇到不认识的函数或写法时，
//! 已经切出来的名称仍然有效。这一点与 [`crate::superpage`] 的语法树解析不同——后者在部分
//! `CASE` 写法上会整条放弃，连带丢掉其中的字段引用。

use std::ops::Range;

/// 不是变量也不是函数的关键字。
const KEYWORDS: [&str; 17] = [
    "AND", "OR", "NOT", "IS", "NULL", "CASE", "WHEN", "THEN", "ELSE", "END", "IN", "LIKE",
    "BETWEEN", "TRUE", "FALSE", "DISTINCT", "AS",
];

/// 写成单词的比较符，后面跟着要比较的值。不能当关键字：列也可以叫这些名字。
const WORD_OPERATORS: [&str; 3] = ["CONTAINS", "STARTSWITH", "ENDSWITH"];

/// 词法单元；关心的只有名称，其余只用来判断名称的上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// 以 `.` 相连的名称，以及它在原文中的字节范围。
    Name(Vec<String>, Range<usize>),
    /// 字符串或数字常量。
    Literal,
    Symbol(char),
}

/// 表达式里出现的一个名称。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameUse {
    /// 以 `.` 相连的各段，方括号已去掉。
    pub chain: Vec<String>,
    /// 在原文中的字节范围。
    pub span: Range<usize>,
    /// `C2:C9` 这类区域引用的终点；只会出现在单段名称上。
    pub range_end: Option<String>,
}

/// 提取表达式里的全部名称，不含函数名与关键字。
///
/// # Errors
///
/// 字符串或方括号没有闭合时返回说明；此时无法判断哪些文字是名称，不给出部分结果。
pub fn names(expression: &str) -> Result<Vec<NameUse>, String> {
    let tokens = tokenize(expression)?;
    let mut uses = Vec::new();
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        index += 1;
        let Token::Name(chain, span) = token else {
            continue;
        };
        if let [word] = chain.as_slice() {
            let is_bare = !expression[span.clone()].starts_with('[');
            let is_keyword = KEYWORDS
                .iter()
                .any(|keyword| keyword.eq_ignore_ascii_case(word));
            let is_operator = WORD_OPERATORS
                .iter()
                .any(|operator| operator.eq_ignore_ascii_case(word))
                && matches!(tokens.get(index), Some(Token::Literal | Token::Name(..)));
            if tokens.get(index) == Some(&Token::Symbol('('))
                || (is_bare && (is_keyword || is_operator))
            {
                continue;
            }
        }
        let mut name = NameUse {
            chain: chain.clone(),
            span: span.clone(),
            range_end: None,
        };
        if let (Some(Token::Symbol(':')), Some(Token::Name(end, end_span))) =
            (tokens.get(index), tokens.get(index + 1))
            && let [end] = end.as_slice()
        {
            name.range_end = Some(end.clone());
            name.span.end = end_span.end;
            index += 2;
        }
        uses.push(name);
    }
    Ok(uses)
}

/// 取出文字中的 `${...}` 宏，返回各宏的内容。
///
/// 宏内的字符串常量可以含 `}`，按引号配对跳过；没有闭合的 `${` 视为普通文字。
pub fn macros(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let body = &rest[start + 2..];
        let mut quote = None;
        let end = body.char_indices().find_map(|(at, current)| {
            match quote {
                Some(open) if open == current => quote = None,
                Some(_) => {}
                None if matches!(current, '\'' | '"') => quote = Some(current),
                None if current == '}' => return Some(at),
                None => {}
            }
            None
        });
        let Some(end) = end else { break };
        found.push(&body[..end]);
        rest = &body[end + 1..];
    }
    found
}

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut at = 0;
    while let Some(current) = input[at..].chars().next() {
        if current.is_whitespace() {
            at += current.len_utf8();
        } else if let Some(comment) = comment_length(&input[at..]) {
            at += comment;
        } else if matches!(current, '\'' | '"') {
            at = read_quoted(input, at + 1, current)?.1;
            tokens.push(Token::Literal);
        } else if current.is_ascii_digit() {
            at = end_of(input, at, |value| value.is_ascii_digit() || value == '.');
            tokens.push(Token::Literal);
        } else if current == '[' || is_name_char(current) {
            let start = at;
            let mut chain = Vec::new();
            loop {
                let (name, next) = read_name(input, at)?;
                chain.push(name);
                at = next;
                let continues = input[at..].strip_prefix('.').is_some_and(|rest| {
                    rest.starts_with(|value: char| value == '[' || is_name_char(value))
                });
                if !continues {
                    break;
                }
                at += 1;
            }
            tokens.push(Token::Name(chain, start..at));
        } else {
            at += current.len_utf8();
            tokens.push(Token::Symbol(current));
        }
    }
    Ok(tokens)
}

/// 以注释开头时返回注释的长度：`//` 到行尾，`/* */` 到结束符；没有闭合的 `/*` 一直到末尾。
fn comment_length(rest: &str) -> Option<usize> {
    if rest.starts_with("//") {
        return Some(rest.find('\n').unwrap_or(rest.len()));
    }
    let body = rest.strip_prefix("/*")?;
    Some(body.find("*/").map_or(rest.len(), |end| end + 4))
}

fn is_name_char(value: char) -> bool {
    value.is_alphanumeric() || matches!(value, '_' | '$' | '@')
}

fn end_of(input: &str, start: usize, accepts: impl Fn(char) -> bool) -> usize {
    input[start..]
        .find(|value| !accepts(value))
        .map_or(input.len(), |length| start + length)
}

/// 读一段名称；`[name]` 写法里 `]]` 表示一个 `]`。
fn read_name(input: &str, start: usize) -> Result<(String, usize), String> {
    if input[start..].starts_with('[') {
        return read_quoted(input, start + 1, ']');
    }
    let end = end_of(input, start, is_name_char);
    Ok((input[start..end].to_string(), end))
}

/// 读到结束符为止，返回内容与结束符之后的位置；连续两个结束符表示字面量。
fn read_quoted(input: &str, start: usize, close: char) -> Result<(String, usize), String> {
    let mut text = String::new();
    let mut at = start;
    while let Some(length) = input[at..].find(close) {
        text.push_str(&input[at..at + length]);
        at += length + close.len_utf8();
        if !input[at..].starts_with(close) {
            return Ok((text, at));
        }
        text.push(close);
        at += close.len_utf8();
    }
    Err(format!("unterminated {close} in expression"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chains(expression: &str) -> Vec<String> {
        names(expression)
            .expect("expression should tokenize")
            .iter()
            .map(|name| name.chain.join("."))
            .collect()
    }

    /// 函数、关键字、字符串与数字都不是名称；换行的 CASE 不影响提取。
    #[test]
    fn only_names_are_extracted() {
        assert_eq!(
            chains(
                "CASE WHEN CONTAINS(date1,'[')=TRUE\nTHEN SUM(model1.收入)/10000 ELSE model1.NY.year END"
            ),
            ["date1", "model1.收入", "model1.NY.year"]
        );
        assert!(chains("SUM(1.5) AND 'model1.a'").is_empty());
    }

    /// 注释掉的部分不是引用；字符串里的 `//` 不是注释。
    #[test]
    fn comments_are_skipped() {
        assert_eq!(
            chains("//model1.a\nmodel1.b/2 /* model1.c\n */ + IF(x='http://y', model1.d, 0) //e"),
            ["model1.b", "x", "model1.d"]
        );
        assert!(chains("/* model1.a").is_empty());
    }

    /// 方括号里的任何文字都是名称，包括关键字和 `]]`。
    #[test]
    fn bracketed_names_are_literal() {
        assert_eq!(
            chains("model1.[a]]b].[c d]+[END]"),
            ["model1.a]b.c d", "END"]
        );
    }

    /// 区域引用合成一个名称，跨度覆盖两端。
    #[test]
    fn ranges_keep_both_ends() {
        let uses = names("SUM(C2:D9)").expect("range should tokenize");
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].chain, ["C2"]);
        assert_eq!(uses[0].range_end.as_deref(), Some("D9"));
        assert_eq!(uses[0].span, 4..9);
    }

    /// 未闭合时报错，不给半截结果。
    #[test]
    fn unterminated_text_is_an_error() {
        assert!(names("model1.a='x").is_err());
        assert!(names("model1.[a").is_err());
    }

    /// 宏内引号里的右花括号不是结尾。
    #[test]
    fn macros_skip_quoted_braces() {
        assert_eq!(
            macros("${a.b}元 ${IF(c,'}',d)} ${e"),
            ["a.b", "IF(c,'}',d)"]
        );
        assert!(macros("plain }").is_empty());
    }
}
