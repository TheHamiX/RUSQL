//! Portable SQL data dump built from catalog values, never diagnostic strings.

use crate::catalog::Catalog;
use crate::error::Result;
use crate::value::Value;

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sql_literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Boolean(true) => "TRUE".into(),
        Value::Boolean(false) => "FALSE".into(),
        Value::Integer(integer) => integer.to_string(),
        // Quoted decimal text is converted by the declared REAL column. This
        // handles NaN/infinity and avoids reinterpreting integer-shaped reals.
        Value::Real(real) => format!("'{}'", real),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Blob(bytes) => {
            use std::fmt::Write;
            let mut literal = String::from("X'");
            for byte in bytes {
                write!(literal, "{byte:02X}").expect("writing to String cannot fail");
            }
            literal.push('\'');
            literal
        }
    }
}

/// Emit schema/index metadata first, then deterministic INSERT statements.
/// Transaction control is left to the restore API's atomic batch.
pub(crate) fn export_catalog(cat: &Catalog, schema: &str) -> Result<String> {
    let mut output = schema.to_string();
    for table in cat.tables.values() {
        let columns = table
            .columns
            .iter()
            .map(|column| quote_ident(&column.name))
            .collect::<Vec<_>>()
            .join(", ");
        for row in &table.rows {
            output.push_str("INSERT INTO ");
            output.push_str(&quote_ident(&table.name));
            output.push_str(" (");
            output.push_str(&columns);
            output.push_str(") VALUES (");
            for (index, value) in row.iter().enumerate() {
                if index != 0 {
                    output.push_str(", ");
                }
                output.push_str(&sql_literal(value));
            }
            output.push_str(");\n");
        }
    }
    for trigger in cat.triggers.values() {
        if let Ok(sql) = crate::render::trigger_sql(trigger) {
            output.push_str(&sql);
            output.push('\n');
        }
    }
    Ok(output)
}
