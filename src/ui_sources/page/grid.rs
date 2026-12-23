//! 报表网格：单元格地址与行列标题。
//!
//! 被合并单元格盖住的位置在源文件里不占位（与 HTML 表格相同），列号要按跨度还原，
//! 否则公式里的 `C2` 会指到别的单元格。

use crate::ui_sources::{project::items, text};
use serde_json::Value;
use std::collections::HashMap;

/// 合并跨度的上限；超出只可能是损坏的数据，不为它展开整片网格。
const MAX_SPAN: u64 = 1_000;

/// 一次区域引用最多展开的单元格数。
const MAX_RANGE_CELLS: usize = 100_000;

pub(super) struct Cell<'v> {
    pub value: &'v Value,
    /// 在工作表内的位置，如 `rows[1].cells[2]`。
    pub json_path: String,
    row: usize,
    column: usize,
    height: usize,
    width: usize,
}

impl Cell<'_> {
    pub fn address(&self) -> String {
        address(self.row, self.column)
    }

    /// 合并区域内的每个地址都指这个单元格。
    pub fn covered_addresses(&self) -> impl Iterator<Item = String> + '_ {
        (self.row..self.row + self.height).flat_map(move |row| {
            (self.column..self.column + self.width).map(move |column| address(row, column))
        })
    }
}

pub(super) struct Grid<'v> {
    cells: Vec<Cell<'v>>,
    /// 每个位置对应 `cells` 的下标。
    covers: HashMap<(usize, usize), usize>,
    columns: usize,
}

impl<'v> Grid<'v> {
    pub fn new(sheet: &'v Value) -> Self {
        let mut grid = Self {
            cells: Vec::new(),
            covers: HashMap::new(),
            columns: 0,
        };
        for (row, line) in items(sheet, "rows").enumerate() {
            let mut column = 0;
            for (index, value) in items(line, "cells").enumerate() {
                while grid.covers.contains_key(&(row, column)) {
                    column += 1;
                }
                let span = |key| {
                    value
                        .get(key)
                        .and_then(Value::as_u64)
                        .map_or(1, |span| span.clamp(1, MAX_SPAN) as usize)
                };
                let cell = Cell {
                    value,
                    json_path: format!("rows[{row}].cells[{index}]"),
                    row,
                    column,
                    height: span("rowspan"),
                    width: span("colspan"),
                };
                for covered_row in row..row + cell.height {
                    for covered_column in column..column + cell.width {
                        grid.covers
                            .insert((covered_row, covered_column), grid.cells.len());
                    }
                }
                column += cell.width;
                grid.columns = grid.columns.max(column);
                grid.cells.push(cell);
            }
        }
        grid
    }

    pub fn cells(&self) -> impl Iterator<Item = &Cell<'v>> {
        self.cells.iter()
    }

    fn label_at(&self, row: usize, column: usize) -> Option<(usize, String)> {
        let index = *self.covers.get(&(row, column))?;
        Some((index, label(self.cells[index].value)?))
    }

    /// 左侧最近的静态文字，跳过序号。
    pub fn row_label(&self, cell: &Cell<'_>) -> Option<String> {
        (0..cell.column)
            .rev()
            .filter_map(|column| self.label_at(cell.row, column))
            .map(|(_, text)| text)
            .find(|text| !is_ordinal(text))
    }

    /// 上方最近一组连续表头，自上而下拼接；跨行合并的表头只取一次。
    pub fn column_label(&self, cell: &Cell<'_>) -> Option<String> {
        let mut headers: Vec<(usize, String)> = Vec::new();
        for row in (0..cell.row).rev() {
            match self.label_at(row, cell.column) {
                Some((index, text)) => {
                    if headers.last().is_none_or(|(last, _)| *last != index) {
                        headers.push((index, text));
                    }
                }
                None if headers.is_empty() => {}
                None => break,
            }
        }
        // 横跨全表的是标题行，不是列名
        let names: Vec<String> = headers
            .into_iter()
            .rev()
            .filter(|(index, _)| self.columns <= 1 || self.cells[*index].width < self.columns)
            .map(|(_, text)| text)
            .collect();
        (!names.is_empty()).then(|| names.join(" / "))
    }
}

/// 单元格里的静态文字，写在 `text` 或不带等号的 `value` 中；含宏的文字运行时才确定。
fn label(cell: &Value) -> Option<String> {
    text(cell, "text")
        .or_else(|| text(cell, "value").filter(|value| !value.starts_with('=')))
        .filter(|label| !label.contains("${"))
        .map(|label| label.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|label| !label.is_empty())
}

/// 序号，例如 `1.2.3`、`（一）`、`三、`。
fn is_ordinal(text: &str) -> bool {
    text.chars().all(|value| {
        value.is_ascii_digit()
            || value.is_ascii_punctuation()
            || "一二三四五六七八九十（）、．".contains(value)
    })
}

/// 0 起的行列转为 `C2` 形式。
fn address(row: usize, column: usize) -> String {
    let mut letters = Vec::new();
    let mut rest = column + 1;
    while rest > 0 {
        rest -= 1;
        letters.push(char::from(b'A' + (rest % 26) as u8));
        rest /= 26;
    }
    letters.reverse();
    format!("{}{}", String::from_iter(letters), row + 1)
}

/// `C2`、`$C$2` 形式的地址转为 0 起的行列。
fn parse_address(address: &str) -> Option<(usize, usize)> {
    let plain: String = address
        .chars()
        .filter(|value| *value != '$')
        .map(|value| value.to_ascii_uppercase())
        .collect();
    let split = plain.find(|value: char| value.is_ascii_digit())?;
    let (letters, digits) = plain.split_at(split);
    let is_address = (1..=3).contains(&letters.len())
        && letters.bytes().all(|value| value.is_ascii_uppercase())
        && digits.bytes().all(|value| value.is_ascii_digit());
    if !is_address {
        return None;
    }
    let column = letters.bytes().fold(0usize, |sum, letter| {
        sum * 26 + usize::from(letter - b'A') + 1
    });
    Some((digits.parse::<usize>().ok()?.checked_sub(1)?, column - 1))
}

/// 两个地址围成的区域内的全部地址；任一端不是地址、或区域过大时为 `None`。
pub(super) fn addresses_between(first: &str, last: &str) -> Option<Vec<String>> {
    let (first, last) = (parse_address(first)?, parse_address(last)?);
    let rows = first.0.min(last.0)..=first.0.max(last.0);
    let columns = first.1.min(last.1)..=first.1.max(last.1);
    let height = rows.end() - rows.start() + 1;
    let width = columns.end() - columns.start() + 1;
    if height.checked_mul(width)? > MAX_RANGE_CELLS {
        return None;
    }
    Some(
        rows.flat_map(|row| columns.clone().map(move |column| address(row, column)))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 合并单元格盖住的位置不占位，地址与列名仍须对齐。
    #[test]
    fn merged_cells_keep_addresses_and_headers_aligned() {
        let sheet = json!({"rows": [
            {"cells": [{"colspan": 4, "text": "某某公司年度决算"}]},
            {"cells": [{"rowspan": 2, "text": "项目"}, {"colspan": 2, "text": "甲园"}, {"rowspan": 2, "text": "合计"}]},
            {"cells": [{"text": "预算"}, {"text": "决算"}]},
            {"cells": [{"value": "1.1"}, {"value": "=a"}, {"value": "=b"}, {"value": "=c"}]},
        ]});
        let grid = Grid::new(&sheet);
        let found: Vec<_> = grid
            .cells()
            .filter(|cell| cell.row == 3)
            .map(|cell| {
                (
                    cell.address(),
                    grid.row_label(cell),
                    grid.column_label(cell),
                )
            })
            .collect();
        let label = |text: &str| Some(text.to_string());
        assert_eq!(
            found,
            [
                ("A4".to_string(), None, label("项目")),
                ("B4".to_string(), None, label("甲园 / 预算")),
                ("C4".to_string(), None, label("甲园 / 决算")),
                ("D4".to_string(), None, label("合计")),
            ]
        );
    }

    /// 地址与行列互转，含两位字母的列；不是地址的名称不认。
    #[test]
    fn addresses_round_trip() {
        for (row, column, text) in [
            (0, 0, "A1"),
            (1, 25, "Z2"),
            (9, 26, "AA10"),
            (0, 701, "ZZ1"),
        ] {
            assert_eq!(address(row, column), text);
            assert_eq!(parse_address(text), Some((row, column)));
        }
        assert_eq!(parse_address("$c$2"), Some((1, 2)));
        for text in ["A0", "abcd1", "A1b", "1A", "收入1", "A"] {
            assert_eq!(parse_address(text), None, "{text}");
        }
    }

    /// 区域两端次序不限；离谱的区域不展开。
    #[test]
    fn ranges_expand_to_addresses() {
        assert_eq!(
            addresses_between("B2", "A1").expect("range"),
            ["A1", "B1", "A2", "B2"]
        );
        assert!(addresses_between("A1", "ZZZ99999999").is_none());
    }
}
