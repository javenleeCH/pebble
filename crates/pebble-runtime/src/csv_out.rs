//! CSV 输出渲染（ch24）：与 DuckDB `COPY … TO … (HEADER, DELIMITER ',')`
//! **逐字节一致**——这是 write 终端三方对拍的前提。
//!
//! 规则全部来自实测（`tools/duckdb.exe` v1.4.1），不是猜的：
//!
//! | 值 | 输出 |
//! |---|---|
//! | null | 裸空（无引号）——与空串区分 |
//! | 空字符串 | `""`（**加引号**，否则与 null 无法区分） |
//! | 含 `,` `"` `\n` `\r` 的字符串 | 双引号包裹，内部 `"` 翻倍 |
//! | 其他字符串 | 原样 |
//! | i64 | 十进制 |
//! | f64 | `{:?}`（`1.0` → `1.0`，`-0.0` 已在读入时规范化为 `0.0`） |
//! | bool | `true` / `false` |
//!
//! 行尾 LF，文件末尾有换行。表头是列名，同样走转义规则。
//!
//! **诚实边界**：f64 的科学计数法格式与 DuckDB 有差异（Rust `1e307` vs DuckDB
//! `1e+307`）——数值相等、字面不同。逐字节对拍的测试对这一项做归一化并注明。

use crate::eval::{Row, Value};
use crate::exec::NativeResult;

/// 渲染为 DuckDB `COPY TO` 兼容的 CSV 文本（含表头，末尾带换行）。
pub fn render_csv_duckdb(result: &NativeResult) -> String {
    let mut out = String::new();
    // 表头：列名按同样的规则转义
    let header: Vec<String> = result
        .columns
        .iter()
        .map(|(_, name)| quote_cell(name))
        .collect();
    out.push_str(&header.join(","));
    out.push('\n');
    for row in &result.rows {
        let cells: Vec<String> = result
            .columns
            .iter()
            .map(|(fid, _)| render_cell(row.get(fid)))
            .collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// 单个值 → CSV 单元。
fn render_cell(v: Option<&Value>) -> String {
    match v {
        // null → 裸空（无引号）：这是与空串区分的关键
        Some(Value::Null) | None => String::new(),
        Some(Value::I64(n)) => n.to_string(),
        Some(Value::F64(f)) => format!("{f:?}"),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Str(s)) => quote_cell(s),
    }
}

/// 字符串单元：需要时加引号并把内部引号翻倍。
///
/// **空串必须加引号**——否则与 null 的裸空无法区分（DuckDB 的规则）。
fn quote_cell(s: &str) -> String {
    let needs_quotes =
        s.is_empty() || s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r');
    if needs_quotes {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// 单行渲染（测试与诊断用）：与 [`render_csv_duckdb`] 的行规则相同，不含表头。
pub fn render_row_duckdb(row: &Row, columns: &[(u32, String)]) -> String {
    columns
        .iter()
        .map(|(fid, _)| render_cell(row.get(fid)))
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::Row;

    fn cell(v: Value) -> String {
        render_cell(Some(&v))
    }

    /// null 与空串必须可区分——这是 CSV 里最容易丢的语义。
    #[test]
    fn null_and_empty_string_are_distinguishable() {
        assert_eq!(cell(Value::Null), "", "null 是裸空");
        assert_eq!(cell(Value::Str(String::new())), "\"\"", "空串加引号");
    }

    #[test]
    fn strings_quote_only_when_needed() {
        assert_eq!(cell(Value::Str("plain".into())), "plain");
        assert_eq!(cell(Value::Str("has,comma".into())), "\"has,comma\"");
        assert_eq!(cell(Value::Str("has\"quote".into())), "\"has\"\"quote\"");
        assert_eq!(cell(Value::Str("has\nnewline".into())), "\"has\nnewline\"");
        assert_eq!(cell(Value::Str("has\rreturn".into())), "\"has\rreturn\"");
        // 空格不需要引号（DuckDB 默认不因空格加引号）
        assert_eq!(cell(Value::Str(" leading".into())), " leading");
    }

    #[test]
    fn scalars_render_like_duckdb() {
        assert_eq!(cell(Value::I64(-42)), "-42");
        assert_eq!(cell(Value::I64(i64::MAX)), "9223372036854775807");
        assert_eq!(cell(Value::Bool(true)), "true");
        assert_eq!(cell(Value::Bool(false)), "false");
        // f64：`{:?}` 保持小数点（to_string 会把 1.0 变成 "1"）
        assert_eq!(cell(Value::F64(1.0)), "1.0");
        assert_eq!(cell(Value::F64(1.5)), "1.5");
        assert_eq!(cell(Value::F64(0.0)), "0.0");
    }

    /// 表头与行尾：LF 换行，末尾带换行。
    #[test]
    fn full_render_has_header_and_trailing_newline() {
        let mut r1 = Row::new();
        r1.insert(0, Value::I64(1));
        r1.insert(1, Value::Str("a,b".into()));
        let mut r2 = Row::new();
        r2.insert(0, Value::Null);
        r2.insert(1, Value::Str(String::new()));

        let result = NativeResult {
            rows: vec![r1, r2],
            columns: vec![(0, "id".into()), (1, "s".into())],
        };
        let csv = render_csv_duckdb(&result);
        assert_eq!(csv, "id,s\n1,\"a,b\"\n,\"\"\n");
        assert!(csv.ends_with('\n'), "末尾必须带换行");
    }

    /// 列名本身需要转义时同样处理。
    #[test]
    fn header_names_are_quoted_when_needed() {
        let result = NativeResult {
            rows: vec![],
            columns: vec![(0, "has,comma".into()), (1, "plain".into())],
        };
        assert_eq!(render_csv_duckdb(&result), "\"has,comma\",plain\n");
    }
}
