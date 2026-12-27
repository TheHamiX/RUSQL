//! PRAGMA introspection and connection-local/persistent setters over a catalog.

use crate::ast::{Expr, ForeignKeyAction, TableConstraint};
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::execution::PragmaSettings;
use crate::params::Bindings;
use crate::value::Value;
use crate::{QueryResult, Row};

pub(crate) const USER_VERSION_KEY: &str = "pragma:user_version";

pub(crate) fn is_session_setter(name: &str) -> bool {
    matches!(
        name,
        "foreign_keys" | "case_sensitive_like" | "busy_timeout" | "journal_mode" | "synchronous"
    )
}

pub(crate) fn is_setter(name: &str) -> bool {
    is_session_setter(name) || name == "user_version"
}

/// Session-wide introspection for the oldest commit sequence pinned by a live
/// snapshot. The disk engine answers it from its snapshot registry.
pub(crate) fn is_oldest_pinned_commit_seq(name: &str) -> bool {
    name == "oldest_pinned_commit_seq"
}

fn empty_select() -> QueryResult {
    QueryResult::Select {
        columns: Vec::new(),
        rows: Vec::new(),
    }
}

fn timeout_select(millis: u64) -> QueryResult {
    QueryResult::Select {
        columns: vec!["timeout".into()],
        rows: vec![vec![Value::Integer(millis.min(i64::MAX as u64) as i64)]],
    }
}

fn journal_select() -> QueryResult {
    QueryResult::Select {
        columns: vec!["journal_mode".into()],
        rows: vec![vec![Value::Text("wal".into())]],
    }
}

fn boolean_value(name: &str, value: &Value) -> Result<bool> {
    match value {
        Value::Null => Ok(false),
        Value::Boolean(flag) => Ok(*flag),
        Value::Integer(0) => Ok(false),
        Value::Integer(1) => Ok(true),
        Value::Text(text) => match text.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "1" => Ok(true),
            "off" | "false" | "no" | "0" => Ok(false),
            _ => Err(Error::new(format!("PRAGMA {name} requires ON or OFF"))),
        },
        _ => Err(Error::new(format!("PRAGMA {name} requires ON or OFF"))),
    }
}

fn timeout_value(value: &Value) -> Result<u64> {
    let invalid =
        || Error::new("PRAGMA busy_timeout requires a non-negative integer number of milliseconds");
    match value {
        Value::Integer(value) if *value >= 0 => Ok(*value as u64),
        Value::Text(text) if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) => {
            text.parse().map_err(|_| invalid())
        }
        _ => Err(invalid()),
    }
}

fn user_version_value(value: &Value) -> Result<i32> {
    let invalid = || Error::new("PRAGMA user_version requires a 32-bit signed integer");
    match value {
        Value::Null => Ok(0),
        Value::Integer(value) => i32::try_from(*value).map_err(|_| invalid()),
        Value::Text(text) => text.trim().parse::<i32>().map_err(|_| invalid()),
        _ => Err(invalid()),
    }
}

fn journal_mode_value(value: &Value) -> Result<&'static str> {
    match value {
        Value::Null => Ok("wal"),
        Value::Text(mode) if mode.eq_ignore_ascii_case("wal") => Ok("wal"),
        other => Err(Error::new(format!(
            "unsupported journal_mode: {} (only wal is supported)",
            other.to_display()
        ))),
    }
}

fn synchronous_value(value: &Value) -> Result<crate::execution::SyncMode> {
    use crate::execution::SyncMode;
    match value {
        Value::Null => Ok(SyncMode::Full),
        Value::Boolean(false) => Ok(SyncMode::Off),
        Value::Boolean(true) => Ok(SyncMode::Full),
        Value::Integer(0) => Ok(SyncMode::Off),
        Value::Integer(1) => Ok(SyncMode::Normal),
        Value::Integer(2) => Ok(SyncMode::Full),
        Value::Text(text) => match text.to_ascii_lowercase().as_str() {
            "0" | "off" => Ok(SyncMode::Off),
            "1" | "normal" => Ok(SyncMode::Normal),
            "2" | "full" => Ok(SyncMode::Full),
            _ => Err(Error::new(
                "PRAGMA synchronous requires FULL, NORMAL or OFF",
            )),
        },
        _ => Err(Error::new(
            "PRAGMA synchronous requires FULL, NORMAL or OFF",
        )),
    }
}

/// Validate and apply a connection-local PRAGMA setter.
pub(crate) fn set_session(
    name: &str,
    arg: Option<&Value>,
    settings: &mut PragmaSettings,
) -> Result<QueryResult> {
    let value = arg.ok_or_else(|| Error::new(format!("PRAGMA {name} requires a value")))?;
    match name {
        "foreign_keys" => {
            settings.foreign_keys = boolean_value(name, value)?;
            Ok(empty_select())
        }
        "case_sensitive_like" => {
            settings.case_sensitive_like = boolean_value(name, value)?;
            Ok(empty_select())
        }
        "busy_timeout" => {
            if !matches!(value, Value::Null) {
                settings.busy_timeout_ms = timeout_value(value)?;
            }
            Ok(timeout_select(settings.busy_timeout_ms))
        }
        "journal_mode" => {
            journal_mode_value(value)?;
            Ok(journal_select())
        }
        "synchronous" => {
            settings.synchronous = synchronous_value(value)?;
            Ok(QueryResult::Select {
                columns: vec!["synchronous".into()],
                rows: vec![vec![Value::Integer(settings.synchronous.code())]],
            })
        }
        _ => Err(Error::new(format!("unsupported pragma: {name}"))),
    }
}

/// Apply a PRAGMA setter in the shared statement executor.
pub(crate) fn set(
    cat: &mut Catalog,
    name: &str,
    arg: Option<&Value>,
    bindings: &Bindings<'_>,
) -> Result<QueryResult> {
    let value = arg.ok_or_else(|| Error::new(format!("PRAGMA {name} requires a value")))?;
    if is_session_setter(name) {
        let mut settings = bindings.pragma_settings();
        let result = set_session(name, Some(value), &mut settings)?;
        bindings.set_foreign_keys(settings.foreign_keys);
        bindings.set_case_sensitive_like(settings.case_sensitive_like);
        bindings.set_busy_timeout_ms(settings.busy_timeout_ms);
        bindings.set_synchronous(settings.synchronous);
        return Ok(result);
    }
    if name == "user_version" {
        cat.user_version = user_version_value(value)?;
        return Ok(empty_select());
    }
    Err(Error::new(format!("unsupported pragma: {name}")))
}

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
        "foreign_key_check" => {
            if arg.is_some() {
                table_argument(name, arg)?;
            }
            &["table", "rowid", "parent", "fkid"]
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
        "quick_check" => &["quick_check"],
        "foreign_keys" => {
            if arg.is_some() {
                &[]
            } else {
                &["foreign_keys"]
            }
        }
        "case_sensitive_like" => {
            if arg.is_some() {
                &[]
            } else {
                &["case_sensitive_like"]
            }
        }
        "busy_timeout" => &["timeout"],
        "user_version" => {
            if arg.is_some() {
                &[]
            } else {
                &["user_version"]
            }
        }
        "database_list" => {
            no_argument(name, arg)?;
            &["seq", "name", "file"]
        }
        "encoding" => {
            no_argument(name, arg)?;
            &["encoding"]
        }
        "journal_mode" => &["journal_mode"],
        "synchronous" => &["synchronous"],
        "format_version" => &["format_version"],
        "wal_checkpoint" => &["busy", "log", "checkpointed"],
        "oldest_pinned_commit_seq" => {
            no_argument(name, arg)?;
            &["oldest_pinned_commit_seq"]
        }
        "active_writers" => {
            no_argument(name, arg)?;
            &["active_writers"]
        }
        "resource_stats" => {
            no_argument(name, arg)?;
            crate::v2::resources::PRAGMA_COLUMNS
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
    settings: PragmaSettings,
) -> Result<(Vec<String>, Vec<Row>)> {
    let columns = schema(name, arg)?;
    if arg.is_some() && is_setter(name) {
        let rows = match name {
            "busy_timeout" => vec![vec![Value::Integer(
                settings.busy_timeout_ms.min(i64::MAX as u64) as i64,
            )]],
            "journal_mode" => vec![vec![Value::Text("wal".into())]],
            "synchronous" => vec![vec![Value::Integer(settings.synchronous.code())]],
            _ => Vec::new(),
        };
        return Ok((columns, rows));
    }
    let rows = match name {
        "table_info" => {
            let table = table_argument(name, arg)?;
            match cat.get_table(table).ok() {
                Some(table) => table
                    .columns
                    .iter()
                    .filter(|column| !column.hidden)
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
                            Value::Integer(i64::from(column.hidden)),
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
                for raw in constraints.iter().rev() {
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
                        let target = referenced_columns
                            .get(seq)
                            .cloned()
                            .map(Value::Text)
                            .unwrap_or(Value::Null);
                        rows.push(vec![
                            Value::Integer(id),
                            Value::Integer(seq as i64),
                            Value::Text(referenced_table.clone()),
                            Value::Text(column.clone()),
                            target,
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
        "integrity_check" | "quick_check" => vec![vec![Value::Text("ok".into())]],
        "foreign_keys" => vec![vec![Value::Integer(i64::from(settings.foreign_keys))]],
        "case_sensitive_like" => vec![vec![Value::Integer(i64::from(
            settings.case_sensitive_like,
        ))]],
        "busy_timeout" => vec![vec![Value::Integer(
            settings.busy_timeout_ms.min(i64::MAX as u64) as i64,
        )]],
        "user_version" => vec![vec![Value::Integer(i64::from(cat.user_version))]],
        "database_list" => vec![vec![
            Value::Integer(0),
            Value::Text("main".into()),
            Value::Text(String::new()),
        ]],
        "encoding" => vec![vec![Value::Text("UTF-8".into())]],
        "journal_mode" => vec![vec![Value::Text("wal".into())]],
        "synchronous" => vec![vec![Value::Integer(settings.synchronous.code())]],
        "format_version" => vec![vec![Value::Integer(i64::from(crate::FORMAT_VERSION))]],
        "wal_checkpoint" => vec![vec![
            Value::Integer(0),
            Value::Integer(0),
            Value::Integer(0),
        ]],
        name if is_oldest_pinned_commit_seq(name) => vec![vec![Value::Null]],
        "active_writers" => vec![vec![Value::Integer(0)]],
        "resource_stats" => {
            vec![crate::v2::resources::ResourceStats::default().pragma_values()]
        }
        "page_size" => vec![vec![Value::Integer(4096)]],
        "collation_list" => vec![vec![Value::Integer(0), Value::Text("BINARY".into())]],
        _ => unreachable!("schema validated pragma name"),
    };
    Ok((columns, rows))
}
