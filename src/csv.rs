//! Strict UTF-8 CSV interchange with an explicit NULL representation.

use crate::ast::{Expr, Statement};
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::value::{decode_hex, DataType, Value};
use std::collections::HashSet;

#[derive(Debug, PartialEq)]
pub(crate) struct Field {
    pub text: String,
    pub quoted: bool,
}

fn parse(input: &str) -> Result<Vec<Vec<Field>>> {
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut text = String::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut pending = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    text.push('"');
                } else {
                    in_quotes = false;
                    after_quote = true;
                }
            } else {
                text.push(ch);
            }
            continue;
        }
        if after_quote && !matches!(ch, ',' | '\r' | '\n') {
            return Err(Error::new(format!(
                "CSV record {}: unexpected text after closing quote",
                records.len() + 1
            )));
        }
        match ch {
            '"' if text.is_empty() && !pending => {
                quoted = true;
                in_quotes = true;
                pending = true;
            }
            '"' => {
                return Err(Error::new(format!(
                    "CSV record {}: quote inside unquoted field",
                    records.len() + 1
                )))
            }
            ',' => {
                record.push(Field {
                    text: std::mem::take(&mut text),
                    quoted,
                });
                quoted = false;
                after_quote = false;
                pending = false;
            }
            '\r' | '\n' => {
                if ch == '\r' && chars.next() != Some('\n') {
                    return Err(Error::new(format!(
                        "CSV record {}: expected LF after CR",
                        records.len() + 1
                    )));
                }
                record.push(Field {
                    text: std::mem::take(&mut text),
                    quoted,
                });
                records.push(std::mem::take(&mut record));
                quoted = false;
                after_quote = false;
                pending = false;
            }
            other => {
                text.push(other);
                pending = true;
            }
        }
    }
    if in_quotes {
        return Err(Error::new(format!(
            "CSV record {}: unterminated quoted field",
            records.len() + 1
        )));
    }
    if pending || !record.is_empty() {
        record.push(Field { text, quoted });
        records.push(record);
    }
    Ok(records)
}

fn write_field(output: &mut String, text: &str, is_null: bool) {
    if is_null {
        output.push_str("\\N");
    } else if text == "\\N" || text.contains([',', '"', '\r', '\n']) || text.is_empty() {
        output.push('"');
        for ch in text.chars() {
            if ch == '"' {
                output.push('"');
            }
            output.push(ch);
        }
        output.push('"');
    } else {
        output.push_str(text);
    }
}

pub(crate) fn prepare_import(cat: &Catalog, table: &str, input: &str) -> Result<Option<Statement>> {
    let table = cat.get_table(table)?;
    let records = parse(input)?;
    let header = records
        .first()
        .ok_or_else(|| Error::new("CSV requires a header row"))?;
    let mut seen = HashSet::new();
    let mut positions = Vec::with_capacity(header.len());
    let mut columns = Vec::with_capacity(header.len());
    for field in header {
        let name = field.text.to_ascii_lowercase();
        if !seen.insert(name.clone()) {
            return Err(Error::new(format!("duplicate CSV header: {name}")));
        }
        let pos = table
            .column_index(&name)
            .ok_or_else(|| Error::new(format!("unknown CSV column: {name}")))?;
        positions.push(pos);
        columns.push(name);
    }
    let mut rows = Vec::with_capacity(records.len().saturating_sub(1));
    for (index, record) in records.into_iter().skip(1).enumerate() {
        if record.len() != columns.len() {
            return Err(Error::new(format!(
                "CSV record {}: expected {} fields, found {}",
                index + 2,
                columns.len(),
                record.len()
            )));
        }
        let mut row = Vec::with_capacity(record.len());
        for (field, pos) in record.into_iter().zip(&positions) {
            let value = if !field.quoted && field.text == "\\N" {
                Value::Null
            } else if table.columns[*pos].data_type == DataType::Blob {
                let hex = field
                    .text
                    .strip_prefix("X'")
                    .or_else(|| field.text.strip_prefix("x'"))
                    .and_then(|text| text.strip_suffix('\''))
                    .ok_or_else(|| {
                        Error::new(format!(
                            "CSV record {}, column '{}': BLOB requires X'HEX' or unquoted \\N",
                            index + 2,
                            table.columns[*pos].name
                        ))
                    })?;
                Value::Blob(decode_hex(hex).map_err(|error| {
                    Error::new(format!(
                        "CSV record {}, column '{}': {error}",
                        index + 2,
                        table.columns[*pos].name
                    ))
                })?)
            } else {
                Value::Text(field.text)
            };
            let value = value
                .coerce_to(table.columns[*pos].data_type)
                .map_err(|error| {
                    Error::new(format!(
                        "CSV record {}, column '{}': {error}",
                        index + 2,
                        table.columns[*pos].name
                    ))
                })?;
            row.push(Expr::Literal(value));
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Ok(None);
    }
    Ok(Some(Statement::Insert {
        table: table.name.clone(),
        columns,
        rows,
        or_conflict: None,
        on_conflict: None,
        returning: Vec::new(),
    }))
}

pub(crate) fn export_table(cat: &Catalog, table: &str) -> Result<String> {
    let table = cat.get_table(table)?;
    let mut output = String::new();
    for (index, column) in table.columns.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        write_field(&mut output, &column.name, false);
    }
    output.push_str("\r\n");
    for row in &table.rows {
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                output.push(',');
            }
            // f64's shortest decimal representation roundtrips finite values,
            // including subnormals and negative zero. NaN/inf parse explicitly
            // through the REAL column's conversion on import.
            let text = match value {
                Value::Real(real) => real.to_string(),
                other => other.to_text(),
            };
            write_field(&mut output, &text, value.is_null());
        }
        output.push_str("\r\n");
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quotes_unicode_and_multiline_records() {
        let rows = parse("name,note\r\n\"علی\",\"a,\"\"b\"\"\nline\"\r\n").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][0].text, "علی");
        assert_eq!(rows[1][1].text, "a,\"b\"\nline");
        assert!(rows[1][1].quoted);
    }

    #[test]
    fn preserves_quotedness_empty_fields_and_record_boundaries() {
        let rows = parse("a,b,c\n\\N,\"\\N\",\"\"\n,,").unwrap();
        assert_eq!(rows.len(), 3);
        assert!(!rows[1][0].quoted);
        assert!(rows[1][1].quoted);
        assert_eq!(rows[2].len(), 3);
        assert!(parse("").unwrap().is_empty());
        assert_eq!(parse("\n").unwrap()[0].len(), 1);
    }

    #[test]
    fn rejects_malformed_quoting_and_bare_carriage_returns() {
        for input in ["a\"b", "\"unclosed", "\"a\" x", "a\rb", "a\r"] {
            assert!(parse(input).is_err(), "accepted {input:?}");
        }
    }

    #[test]
    fn writes_null_sentinel_text_unambiguously() {
        let mut output = String::new();
        write_field(&mut output, "\\N", false);
        assert_eq!(output, "\"\\N\"");
        output.clear();
        write_field(&mut output, "a,\"b\"\n", false);
        assert_eq!(output, "\"a,\"\"b\"\"\n\"");
        output.clear();
        write_field(&mut output, "\\N", true);
        assert_eq!(output, "\\N");
    }
}
