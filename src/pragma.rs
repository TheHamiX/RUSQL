//! Read-only PRAGMA introspection over a catalog.

use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::value::Value;
use crate::Row;

fn table_argument<'a>(name: &str, arg: Option<&'a Value>) -> Result<&'a str> {
    match arg {
        Some(Value::Text(table)) => Ok(table),
        Some(_) => Err(Error::new(format!("PRAGMA {name} requires a table name"))),
        None => Err(Error::new(format!("PRAGMA {name} requires a table name"))),
    }
}

fn no_argument(name: &str, arg: Option<&Value>) -> Result<()> {
    if arg.is_some() {
        return Err(Error::new(format!(
            "PRAGMA {name} does not accept an argument"
        )));
    }
    Ok(())
}

fn default_text(value: &Value) -> Value {
    match value {
        Value::Null => Value::Text("NULL".into()),
        Value::Boolean(b) => Value::Text(if *b { "TRUE" } else { "FALSE" }.into()),
        Value::Integer(n) => Value::Text(n.to_string()),
        Value::Real(f) => Value::Text(f.to_string()),
        Value::Text(s) => Value::Text(format!("'{}'", s.replace('\'', "''"))),
        Value::Blob(_) => Value::Text(value.to_display()),
    }
}

pub(crate) fn schema(name: &str, arg: Option<&Value>) -> Result<Vec<String>> {
    let columns: &[&str] = match name {
        "table_info" => {
            table_argument(name, arg)?;
            &["cid", "name", "type", "notnull", "dflt_value", "pk"]
        }
        "table_list" => {
            no_argument(name, arg)?;
            &["schema", "name", "type", "ncol", "wr", "strict"]
        }
        "index_list" => {
            table_argument(name, arg)?;
            &["seq", "name", "unique", "origin", "partial"]
        }
        "integrity_check" => &["integrity_check"],
        "foreign_keys" => {
            no_argument(name, arg)?;
            &["foreign_keys"]
        }
        "database_list" => {
            no_argument(name, arg)?;
            &["seq", "name", "file"]
        }
        other => {
            return Err(Error::new(format!("unsupported pragma: {other}")));
        }
    };
    Ok(columns.iter().map(|column| column.to_string()).collect())
}

pub(crate) fn rows(
    cat: &Catalog,
    name: &str,
    arg: Option<&Value>,
) -> Result<(Vec<String>, Vec<Row>)> {
    let columns = schema(name, arg)?;
    let rows = match name {
        "table_info" => {
            let table = table_argument(name, arg)?;
            match cat.tables.get(&table.to_ascii_lowercase()) {
                Some(table) => table
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(index, column)| {
                        vec![
                            Value::Integer(index as i64),
                            Value::Text(column.name.clone()),
                            Value::Text(column.data_type.name().to_string()),
                            Value::Integer(i64::from(column.not_null)),
                            column.default.as_ref().map_or(Value::Null, default_text),
                            Value::Integer(i64::from(column.primary_key)),
                        ]
                    })
                    .collect(),
                None => Vec::new(),
            }
        }
        "table_list" => {
            let mut rows = Vec::new();
            for table in cat.tables.values() {
                rows.push(vec![
                    Value::Text("main".into()),
                    Value::Text(table.name.clone()),
                    Value::Text("table".into()),
                    Value::Integer(table.columns.len() as i64),
                    Value::Integer(0),
                    Value::Integer(0),
                ]);
            }
            for view in cat.views.values() {
                rows.push(vec![
                    Value::Text("main".into()),
                    Value::Text(view.name.clone()),
                    Value::Text("view".into()),
                    Value::Integer(view.columns.len() as i64),
                    Value::Integer(0),
                    Value::Integer(0),
                ]);
            }
            rows.sort_by(|a, b| a[1].cmp(&b[1]));
            rows
        }
        "index_list" => {
            let table = table_argument(name, arg)?;
            match cat.tables.get(&table.to_ascii_lowercase()) {
                Some(table) => table
                    .indexes
                    .values()
                    .enumerate()
                    .map(|(index, idx)| {
                        vec![
                            Value::Integer(index as i64),
                            Value::Text(idx.name.clone()),
                            Value::Integer(i64::from(idx.unique)),
                            Value::Text("c".into()),
                            Value::Integer(0),
                        ]
                    })
                    .collect(),
                None => Vec::new(),
            }
        }
        "integrity_check" => vec![vec![Value::Text("ok".into())]],
        "foreign_keys" => vec![vec![Value::Integer(1)]],
        "database_list" => vec![vec![
            Value::Integer(0),
            Value::Text("main".into()),
            Value::Text(String::new()),
        ]],
        _ => unreachable!("schema validated pragma name"),
    };
    Ok((columns, rows))
}
