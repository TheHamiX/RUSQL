use super::*;
use crate::catalog::{Catalog, Table};

impl Session {
    pub(super) fn schema(&self, snapshot: &Snapshot, args: Fields<'_>) -> Reply<Json> {
        only(args, &["table", "names_only", "preview_id", "commit_seq"])?;
        let name = get(args, "table")
            .map(|_| text(args, "table"))
            .transpose()?;
        let names_only = match get(args, "names_only") {
            Some(Json::Bool(b)) => *b,
            None => false,
            _ => return Err(invalid("names_only must be a boolean")),
        };
        let catalog = snapshot.catalog();
        let include = |key: &str| name.is_none_or(|n| n.eq_ignore_ascii_case(key));
        let mut tables = Vec::new();
        let mut write_tables = Vec::new();
        let mut used = 0usize;
        for table in catalog.tables.values().filter(|t| include(&t.name)) {
            let value = if names_only {
                string(&table.name)
            } else {
                describe(catalog, table, self.compiled.hidden_for(&table.name))?
            };
            used = used.saturating_add(render_compact(&value).len());
            if used > self.policy.max_result_bytes {
                return Err(limit(
                    "schema too large; set names_only or choose one table",
                ));
            }
            if self.policy.permits_write(&table.name) {
                write_tables.push(string(&table.name));
            }
            tables.push(value);
        }
        let views = catalog
            .views
            .values()
            .filter(|v| include(&v.name))
            .map(|v| string(&v.name))
            .collect::<Vec<_>>();
        if name.is_some() && tables.is_empty() && views.is_empty() {
            return Err(Failure::new("not_found", "unknown table or view"));
        }
        let mut schema = object([
            ("api_version", string(super::API_VERSION)),
            ("access", string(self.policy.access.label())),
            ("allow_schema", Json::Bool(self.policy.allow_schema)),
            ("write_tables", Json::Array(write_tables)),
            ("insert_only", Json::Bool(self.policy.insert_only)),
            ("commit_seq", string(snapshot.commit_seq().to_string())),
            (
                "schema_version",
                string(snapshot.schema_version().to_string()),
            ),
            (
                "limits",
                object([
                    ("max_rows", number(self.policy.max_rows)),
                    ("max_changes", number(self.policy.max_changes)),
                    ("max_bytes", number(self.policy.max_result_bytes)),
                    ("max_steps", string(self.policy.max_steps.to_string())),
                    (
                        "timeout_ms",
                        number(self.policy.timeout.as_millis() as usize),
                    ),
                ]),
            ),
            ("tables", Json::Array(tables)),
            ("views", Json::Array(views)),
        ]);
        if let Json::Object(fields) = &mut schema {
            if self.approval_required() {
                fields.push(("approval_required".into(), Json::Bool(true)));
            }
        }
        Ok(schema)
    }

    /// Compact schema context for prompt construction: DDL, per-table row
    /// counts, bounded samples and index summaries within the result budget.
    pub(super) fn schema_context(&self, snapshot: &Snapshot, args: Fields<'_>) -> Reply<Json> {
        only(args, &["table", "max_rows", "commit_seq", "preview_id"])?;
        let name = get(args, "table")
            .map(|_| text(args, "table"))
            .transpose()?;
        let sample_rows = positive(args, "max_rows", 10)?;
        let catalog = snapshot.catalog();
        let include = |key: &str| name.is_none_or(|n| n.eq_ignore_ascii_case(key));
        let budget = self.policy.max_result_bytes;
        let mut ddl = Vec::new();
        snapshot.schema_sql(&mut ddl).map_err(Failure::from)?;
        let ddl_text = String::from_utf8_lossy(&ddl).into_owned();
        let ddl: String = ddl_text.chars().take(budget / 4).collect();
        let mut tables = Vec::new();
        for table in catalog.tables.values().filter(|t| include(&t.name)) {
            let quoted = table.name.replace('"', "\"\"");
            let count = snapshot
                .query_params(&format!("SELECT COUNT(*) FROM \"{quoted}\""), &[])
                .map_err(Failure::from)?
                .next()
                .transpose()
                .map_err(Failure::from)?
                .and_then(|row| row.into_iter().next())
                .unwrap_or(Value::Null);
            let count = sql_json_value(count)?;
            let mut samples = Vec::new();
            if let Ok(cursor) = snapshot.query_params(
                &format!("SELECT * FROM \"{quoted}\" LIMIT ?"),
                &[Value::Integer(sample_rows as i64)],
            ) {
                for row in cursor.take(sample_rows.min(4)) {
                    let row = row.map_err(Failure::from)?;
                    samples.push(Json::Array(
                        row.iter().map(json_value).collect::<Reply<_>>()?,
                    ));
                }
            }
            let indexes = table
                .indexes
                .values()
                .map(|index| {
                    object([
                        ("name", string(&index.name)),
                        ("unique", Json::Bool(index.unique)),
                        ("keys", number(index.keys.len())),
                    ])
                })
                .collect::<Vec<_>>();
            tables.push(object([
                ("name", string(&table.name)),
                ("row_count", count),
                ("samples", Json::Array(samples)),
                ("indexes", Json::Array(indexes)),
            ]));
        }
        Ok(object([
            ("api_version", string(super::API_VERSION)),
            ("commit_seq", string(snapshot.commit_seq().to_string())),
            ("ddl", string(ddl)),
            ("tables", Json::Array(tables)),
        ]))
    }
}
fn sql_json_value(value: Value) -> Reply<Json> {
    json_value(&value)
}
fn describe(catalog: &Catalog, table: &Table, hidden: &[String]) -> Reply<Json> {
    let columns = table
        .columns
        .iter()
        .filter(|column| {
            !hidden
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&column.name))
        })
        .map(|c| {
            let mut fields = vec![
                ("name".into(), string(&c.name)),
                ("type".into(), string(c.data_type.name())),
            ];
            for (name, on) in [
                ("primary_key", c.primary_key),
                ("not_null", c.not_null),
                ("unique", c.unique),
                ("autoincrement", c.autoincrement),
            ] {
                if on {
                    fields.push((name.into(), Json::Bool(true)));
                }
            }
            if let Some(collation) = c.collation {
                fields.push(("collation".into(), string(collation.name())));
            }
            if let Some(value) = &c.default {
                fields.push(("default".into(), json_value(value)?));
            }
            Ok(Json::Object(fields))
        })
        .collect::<Reply<_>>()?;
    let indexes = table
        .indexes
        .values()
        .map(|i| {
            let keys = i
                .keys
                .iter()
                .map(|key| Ok(string(crate::render::expr_sql(&key.expr)?)))
                .collect::<Reply<_>>()?;
            let predicate = i
                .where_clause
                .as_ref()
                .map(crate::render::expr_sql)
                .transpose()?
                .map(string)
                .unwrap_or(Json::Null);
            Ok(object([
                ("name", string(&i.name)),
                ("unique", Json::Bool(i.unique)),
                ("keys", Json::Array(keys)),
                ("where", predicate),
            ]))
        })
        .collect::<Reply<_>>()?;
    Ok(object([
        ("name", string(&table.name)),
        ("columns", Json::Array(columns)),
        ("indexes", Json::Array(indexes)),
        (
            "constraints",
            strings(&crate::constraints::schema_lines(catalog, table)),
        ),
    ]))
}
