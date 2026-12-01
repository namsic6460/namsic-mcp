//! Read-only SQL guard and value conversion between JSON and the MySQL protocol.
//!
//! The guard is best-effort (the real guarantee is the read-only DB account and the
//! `START TRANSACTION READ ONLY` wrapper); it exists to give a clear error early.

use std::sync::LazyLock;

use mysql_async::consts::ColumnType;
use mysql_async::{Column, Value};
use regex::Regex;
use serde_json::{Number, Value as Json};

use crate::error::ToolError;

/// Statements allowed as the first keyword.
const READ_ONLY_KEYWORDS: [&str; 6] = ["SELECT", "SHOW", "DESC", "DESCRIBE", "EXPLAIN", "WITH"];
/// MySQL `binary` collation id: string/blob columns with it hold raw bytes.
const BINARY_CHARSET: u16 = 63;

static FILE_ACCESS: LazyLock<Regex> = LazyLock::new(|| {
    // Literal pattern; it cannot fail to compile.
    Regex::new(r"\bLOAD_FILE\s*\(|\bINTO\s+(OUTFILE|DUMPFILE)\b").expect("valid regex")
});

/// Rejects anything but a single read-only statement.
pub fn ensure_read_only(sql: &str) -> Result<(), ToolError> {
    let code = strip_literals_and_comments(sql)?;
    let code = code
        .trim()
        .trim_end_matches(|c: char| c == ';' || c.is_whitespace());
    if code.is_empty() {
        return Err(ToolError::arg("sql is empty."));
    }
    if code.contains(';') {
        return Err(ToolError::arg(
            "Only one statement per call is allowed (found ';' between statements).",
        ));
    }
    let upper = code.to_ascii_uppercase();
    let keyword: String = upper
        .trim_start_matches(|c: char| c == '(' || c.is_whitespace())
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if !READ_ONLY_KEYWORDS.contains(&keyword.as_str()) {
        return Err(ToolError::arg(format!(
            "Read-only: only {} statements are allowed.",
            READ_ONLY_KEYWORDS.join("/")
        )));
    }
    if FILE_ACCESS.is_match(&upper) {
        return Err(ToolError::arg(
            "Read-only: LOAD_FILE() and INTO OUTFILE/DUMPFILE are not allowed.",
        ));
    }
    Ok(())
}

/// Replaces string literals with `''`, quoted identifiers with `` `` `` and comments
/// with a space, so keyword checks only see SQL code. Executable comments
/// (`/*! ... */`, `/*M! ... */`) are rejected because the server runs their content.
fn strip_literals_and_comments(sql: &str) -> Result<String, ToolError> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            '\'' | '"' | '`' => {
                i = skip_quoted(&chars, i, c);
                out.push_str(if c == '`' { "``" } else { "''" });
            }
            '#' => {
                i = skip_line(&chars, i);
                out.push(' ');
            }
            '-' if next == Some('-') && chars.get(i + 2).is_none_or(|ch| ch.is_whitespace()) => {
                i = skip_line(&chars, i);
                out.push(' ');
            }
            '/' if next == Some('*') => {
                let marker = chars.get(i + 2).copied();
                let marker2 = chars.get(i + 3).copied();
                if marker == Some('!') || (marker == Some('M') && marker2 == Some('!')) {
                    return Err(ToolError::arg(
                        "Executable comments (/*! ... */) are not allowed.",
                    ));
                }
                i = skip_block_comment(&chars, i);
                out.push(' ');
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(out)
}

/// Index just past the closing quote (doubled quotes and backslash escapes stay inside).
fn skip_quoted(chars: &[char], start: usize, quote: char) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && quote != '`' {
            i += 2;
        } else if c == quote {
            if chars.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    chars.len()
}

fn skip_line(chars: &[char], start: usize) -> usize {
    chars[start..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(chars.len(), |p| start + p)
}

fn skip_block_comment(chars: &[char], start: usize) -> usize {
    let mut i = start + 2;
    while i + 1 < chars.len() {
        if chars[i] == '*' && chars[i + 1] == '/' {
            return i + 2;
        }
        i += 1;
    }
    chars.len()
}

/// JSON tool parameter → positional statement parameter.
pub fn json_to_param(value: &Json) -> Result<Value, ToolError> {
    Ok(match value {
        Json::Null => Value::NULL,
        Json::Bool(b) => Value::Int(i64::from(*b)),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if let Some(u) = n.as_u64() {
                Value::UInt(u)
            } else {
                Value::Double(n.as_f64().unwrap_or(f64::NAN))
            }
        }
        Json::String(s) => Value::Bytes(s.clone().into_bytes()),
        Json::Array(_) | Json::Object(_) => {
            return Err(ToolError::arg(
                "parameters must be scalars (string, number, boolean or null).",
            ));
        }
    })
}

/// Result cell → JSON. Integers/floats become numbers, binary data becomes `0x…` hex,
/// everything else (including DECIMAL, to keep precision) becomes a string.
/// Strings longer than `max_chars` are cut with a length note.
pub fn cell_to_json(value: &Value, column: &Column, max_chars: usize) -> Json {
    match value {
        Value::NULL => Json::Null,
        Value::Int(i) => Json::from(*i),
        Value::UInt(u) => Json::from(*u),
        Value::Float(f) => float_json(f64::from(*f)),
        Value::Double(d) => float_json(*d),
        Value::Date(y, mo, d, h, mi, s, us) => {
            let mut text = format!("{y:04}-{mo:02}-{d:02}");
            if column.column_type() != ColumnType::MYSQL_TYPE_DATE {
                text.push_str(&format!(" {h:02}:{mi:02}:{s:02}"));
                if *us != 0 {
                    text.push_str(&format!(".{us:06}"));
                }
            }
            Json::String(text)
        }
        Value::Time(neg, days, h, mi, s, us) => {
            let hours = u64::from(*days) * 24 + u64::from(*h);
            let sign = if *neg { "-" } else { "" };
            let mut text = format!("{sign}{hours:02}:{mi:02}:{s:02}");
            if *us != 0 {
                text.push_str(&format!(".{us:06}"));
            }
            Json::String(text)
        }
        Value::Bytes(bytes) => bytes_to_json(bytes, column, max_chars),
    }
}

fn bytes_to_json(bytes: &[u8], column: &Column, max_chars: usize) -> Json {
    let ty = column.column_type();
    // The text protocol sends every value as text; restore numbers by column type.
    if is_integer(ty)
        || matches!(
            ty,
            ColumnType::MYSQL_TYPE_FLOAT | ColumnType::MYSQL_TYPE_DOUBLE
        )
    {
        let text = String::from_utf8_lossy(bytes);
        if let Ok(i) = text.parse::<i64>() {
            return Json::from(i);
        }
        if let Ok(u) = text.parse::<u64>() {
            return Json::from(u);
        }
        if let Ok(f) = text.parse::<f64>() {
            return float_json(f);
        }
        return Json::String(text.into_owned());
    }
    if column.character_set() == BINARY_CHARSET && is_string_like(ty) {
        return Json::String(hex_preview(bytes, max_chars));
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Json::String(truncate(text, max_chars)),
        Err(_) => Json::String(hex_preview(bytes, max_chars)),
    }
}

fn is_integer(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::MYSQL_TYPE_TINY
            | ColumnType::MYSQL_TYPE_SHORT
            | ColumnType::MYSQL_TYPE_LONG
            | ColumnType::MYSQL_TYPE_LONGLONG
            | ColumnType::MYSQL_TYPE_INT24
            | ColumnType::MYSQL_TYPE_YEAR
    )
}

fn is_string_like(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::MYSQL_TYPE_STRING
            | ColumnType::MYSQL_TYPE_VAR_STRING
            | ColumnType::MYSQL_TYPE_VARCHAR
            | ColumnType::MYSQL_TYPE_BLOB
            | ColumnType::MYSQL_TYPE_TINY_BLOB
            | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
            | ColumnType::MYSQL_TYPE_LONG_BLOB
    )
}

fn float_json(f: f64) -> Json {
    Number::from_f64(f).map_or(Json::Null, Json::Number)
}

fn truncate(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}…(truncated, {total} chars)")
}

fn hex_preview(bytes: &[u8], max_chars: usize) -> String {
    let max_bytes = (max_chars / 2).max(1);
    if bytes.len() <= max_bytes {
        return format!("0x{}", hex::encode_upper(bytes));
    }
    format!(
        "0x{}…(truncated, {} bytes)",
        hex::encode_upper(&bytes[..max_bytes]),
        bytes.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(sql: &str) -> String {
        ensure_read_only(sql).unwrap_err().message().to_owned()
    }

    #[test]
    fn allows_read_statements() {
        for sql in [
            "SELECT 1",
            "  select * from t;  ",
            "(SELECT a FROM t) UNION (SELECT b FROM u)",
            "show tables",
            "DESC t",
            "describe t",
            "EXPLAIN SELECT * FROM t",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "-- note\nSELECT 1",
            "/* note */ SELECT 1",
            "# note\nSELECT 1",
            "SELECT ';' AS semi, 'it''s', \"a;b\", `c;d` FROM t",
            "SELECT 'a\\'; DROP TABLE t; --' FROM t",
            "SELECT 'into outfile' FROM t",
        ] {
            assert!(ensure_read_only(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn rejects_writes_and_multi_statements() {
        assert!(rejected("DELETE FROM t").starts_with("Read-only"));
        assert!(rejected("update t set a=1").starts_with("Read-only"));
        assert!(rejected("/* SELECT */ DROP TABLE t").starts_with("Read-only"));
        assert!(rejected("SET @a = 1").starts_with("Read-only"));
        assert!(rejected("SELECT 1; DELETE FROM t").starts_with("Only one statement"));
        assert!(rejected("SELECT 1;\n-- x\nDROP TABLE t").starts_with("Only one statement"));
        assert_eq!(rejected("  ;  "), "sql is empty.");
        assert_eq!(rejected("-- only a comment"), "sql is empty.");
    }

    #[test]
    fn rejects_file_access_and_executable_comments() {
        assert!(rejected("SELECT LOAD_FILE('/etc/passwd')").contains("LOAD_FILE"));
        assert!(rejected("SELECT * FROM t INTO OUTFILE '/tmp/x'").contains("OUTFILE"));
        assert!(rejected("select * from t into  dumpfile '/tmp/x'").contains("OUTFILE"));
        assert!(rejected("SELECT 1 /*! ; DROP TABLE t */").starts_with("Executable"));
        assert!(rejected("SELECT /*M!100000 1 */").starts_with("Executable"));
    }

    #[test]
    fn double_dash_needs_whitespace_to_be_a_comment() {
        // `1--1` is arithmetic, so the `;` after it is code.
        assert!(rejected("SELECT 1--1; DROP TABLE t").starts_with("Only one statement"));
    }

    #[test]
    fn converts_json_params() {
        assert_eq!(json_to_param(&Json::Null).unwrap(), Value::NULL);
        assert_eq!(json_to_param(&Json::Bool(true)).unwrap(), Value::Int(1));
        assert_eq!(
            json_to_param(&serde_json::json!(-5)).unwrap(),
            Value::Int(-5)
        );
        assert_eq!(
            json_to_param(&serde_json::json!(u64::MAX)).unwrap(),
            Value::UInt(u64::MAX)
        );
        assert_eq!(
            json_to_param(&serde_json::json!(1.5)).unwrap(),
            Value::Double(1.5)
        );
        assert_eq!(
            json_to_param(&serde_json::json!("가")).unwrap(),
            Value::Bytes("가".as_bytes().to_vec())
        );
        assert!(json_to_param(&serde_json::json!([1])).is_err());
    }

    fn column(ty: ColumnType, charset: u16) -> Column {
        Column::new(ty).with_name(b"c").with_character_set(charset)
    }

    #[test]
    fn converts_text_protocol_cells_by_column_type() {
        let int = column(ColumnType::MYSQL_TYPE_LONGLONG, BINARY_CHARSET);
        assert_eq!(
            cell_to_json(&Value::Bytes(b"-42".to_vec()), &int, 10),
            Json::from(-42)
        );
        let dbl = column(ColumnType::MYSQL_TYPE_DOUBLE, BINARY_CHARSET);
        assert_eq!(
            cell_to_json(&Value::Bytes(b"1.25".to_vec()), &dbl, 10),
            Json::from(1.25)
        );
        let dec = column(ColumnType::MYSQL_TYPE_NEWDECIMAL, BINARY_CHARSET);
        assert_eq!(
            cell_to_json(&Value::Bytes(b"10.50".to_vec()), &dec, 10),
            Json::from("10.50")
        );
        let text = column(ColumnType::MYSQL_TYPE_VAR_STRING, 224);
        assert_eq!(
            cell_to_json(&Value::Bytes("한글".as_bytes().to_vec()), &text, 10),
            Json::from("한글")
        );
        let bin = column(ColumnType::MYSQL_TYPE_STRING, BINARY_CHARSET);
        assert_eq!(
            cell_to_json(&Value::Bytes(vec![0xAB, 0x01]), &bin, 10),
            Json::from("0xAB01")
        );
        assert_eq!(cell_to_json(&Value::NULL, &text, 10), Json::Null);
    }

    #[test]
    fn truncates_long_cells() {
        let text = column(ColumnType::MYSQL_TYPE_BLOB, 224);
        assert_eq!(
            cell_to_json(&Value::Bytes(b"abcdef".to_vec()), &text, 3),
            Json::from("abc…(truncated, 6 chars)")
        );
        let bin = column(ColumnType::MYSQL_TYPE_BLOB, BINARY_CHARSET);
        assert_eq!(
            cell_to_json(&Value::Bytes(vec![1, 2, 3, 4]), &bin, 4),
            Json::from("0x0102…(truncated, 4 bytes)")
        );
    }

    #[test]
    fn converts_binary_protocol_temporal_values() {
        let date = column(ColumnType::MYSQL_TYPE_DATE, BINARY_CHARSET);
        assert_eq!(
            cell_to_json(&Value::Date(2026, 11, 30, 0, 0, 0, 0), &date, 10),
            Json::from("2026-11-30")
        );
        let dt = column(ColumnType::MYSQL_TYPE_DATETIME, BINARY_CHARSET);
        assert_eq!(
            cell_to_json(&Value::Date(2026, 1, 2, 3, 4, 5, 6), &dt, 10),
            Json::from("2026-01-02 03:04:05.000006")
        );
        let time = column(ColumnType::MYSQL_TYPE_TIME, BINARY_CHARSET);
        assert_eq!(
            cell_to_json(&Value::Time(true, 1, 2, 3, 4, 0), &time, 10),
            Json::from("-26:03:04")
        );
    }
}
