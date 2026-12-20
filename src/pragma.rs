//! Read-only PRAGMA introspection over a catalog.

use crate::ast::{Expr, ForeignKeyAction, TableConstraint};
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

fn index_argument<'a>(name: &str, arg: Option<&'a Value>) -> Result<&'a str> {
    match arg {
        Some(Value::Text(index)) => Ok(index),
        _ => Err(Error::new(format!("PRAGMA {name} requires an index name"))),
    }
}

fn action_name(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::NoAction => "NO ACTION",
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::SetDefault => "SET DEFAULT",
    }
}

fn unwrap_named(mut constraint: &TableConstraint) -> &TableConstraint {
    while let TableConstraint::Named {
        constraint: inner, ..
    } = constraint
    {
        constraint = inner;
    }
    constraint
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
        "table_xinfo" => {
            table_argument(name, arg)?;
            &[
                "cid",
                "name",
                "type",
                "notnull",
                "dflt_value",
                "pk",
                "hidden",
            ]
        }
        "table_list" => {
            no_argument(name, arg)?;
            &["schema", "name", "type", "ncol", "wr", "strict"]
        }
        "index_list" => {
            table_argument(name, arg)?;
            &["seq", "name", "unique", "origin", "partial"]
        }
        "index_info" => {
            index_argument(name, arg)?;
            &["seqno", "cid", "name"]
        }
        "foreign_key_list" => {
            table_argument(name, arg)?;
            &[
                "id",
                "seq",
                "table",
                "from",
                "to",
                "on_update",
                "on_delete",
                "match",
            ]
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
        "encoding" => {
            no_argument(name, arg)?;
            &["encoding"]
        }
        "journal_mode" => {
            no_argument(name, arg)?;
            &["journal_mode"]
        }
        "page_size" => {
            no_argument(name, arg)?;
            &["page_size"]
        }
        "collation_list" => {
            no_argument(name, arg)?;
            &["seq", "name"]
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
            match cat.get_table(table).ok() {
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
        "table_xinfo" => {
            let table = table_argument(name, arg)?;
            match cat.get_table(table).ok() {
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
                            Value::Integer(0),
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
            for table in cat.temp.tables.values() {
                rows.push(vec![
                    Value::Text("temp".into()),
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
            match cat.get_table(table).ok() {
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
        "index_info" => {
            let wanted = index_argument(name, arg)?;
            let mut rows = Vec::new();
            'outer: for table in cat.tables.values().chain(cat.temp.tables.values()) {
                for index in table.indexes.values() {
                    if index.name.eq_ignore_ascii_case(wanted) {
                        for (seqno, key) in index.keys.iter().enumerate() {
                            let (cid, name) = match &key.expr {
                                Expr::Column { table: None, name } => (
                                    table
                                        .columns
                                        .iter()
                                        .position(|c| c.name.eq_ignore_ascii_case(name))
                                        .map_or(-1, |position| position as i64),
                                    Value::Text(name.clone()),
                                ),
                                _ => (-2, Value::Null),
                            };
                            rows.push(vec![
                                Value::Integer(seqno as i64),
                                Value::Integer(cid),
                                name,
                            ]);
                        }
                        break 'outer;
                    }
                }
            }
            rows
        }
        "foreign_key_list" => {
            let table = table_argument(name, arg)?;
            let mut rows = Vec::new();
            if let Some(constraints) = cat.constraints_for(table) {
                let mut id = 0i64;
                for raw in constraints {
                    let TableConstraint::ForeignKey {
                        columns,
                        referenced_table,
                        referenced_columns,
                        on_delete,
                        on_update,
                    } = unwrap_named(raw)
                    else {
                        continue;
                    };
                    for (seq, column) in columns.iter().enumerate() {
                        let target = referenced_columns.get(seq).cloned().or_else(|| {
                            cat.get_table(referenced_table).ok().and_then(|table| {
                                table
                                    .columns
                                    .iter()
                                    .find(|column| column.primary_key)
                                    .map(|column| column.name.clone())
                            })
                        });
                        rows.push(vec![
                            Value::Integer(id),
                            Value::Integer(seq as i64),
                            Value::Text(referenced_table.clone()),
                            Value::Text(column.clone()),
                            Value::Text(target.unwrap_or_default()),
                            Value::Text(action_name(*on_update).into()),
                            Value::Text(action_name(*on_delete).into()),
                            Value::Text("NONE".into()),
                        ]);
                    }
                    id += 1;
                }
            }
            rows
        }
        "integrity_check" => vec![vec![Value::Text("ok".into())]],
        "foreign_keys" => vec![vec![Value::Integer(1)]],
        "database_list" => vec![vec![
            Value::Integer(0),
            Value::Text("main".into()),
            Value::Text(String::new()),
        ]],
        "encoding" => vec![vec![Value::Text("UTF-8".into())]],
        "journal_mode" => vec![vec![Value::Text("wal".into())]],
        "page_size" => vec![vec![Value::Integer(4096)]],
        "collation_list" => vec![vec![Value::Integer(0), Value::Text("BINARY".into())]],
        _ => unreachable!("schema validated pragma name"),
    };
    Ok((columns, rows))
}
