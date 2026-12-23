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
                describe(catalog, table)?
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
}
fn describe(catalog: &Catalog, table: &Table) -> Reply<Json> {
    let columns = table
        .columns
        .iter()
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
