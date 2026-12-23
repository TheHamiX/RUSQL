//! EXPLAIN and EXPLAIN QUERY PLAN output for the chosen access paths.
//!
//! The planner is shared by the resident and disk engines; EXPLAIN reports
//! its chosen path without executing the statement. `EXPLAIN QUERY PLAN`
//! returns SQLite-style `(id, parent, notused, detail)` rows. `EXPLAIN`
//! returns a compact plan trace using SQLite-shaped bytecode columns and a
//! subset of SQLite opcode names; it is not the SQLite virtual machine.

use crate::ast::{Expr, Statement};
use crate::catalog::{Catalog, Table};
use crate::error::{Error, Result};
use crate::exec::QueryResult;
use crate::params::Bindings;
use crate::v2::plan::{self, AccessChoice, AccessPlan, IndexInfo};
use crate::Value;
use std::collections::BTreeSet;

struct Detail {
    opcode: &'static str,
    table: String,
    text: String,
}

pub(crate) fn columns(query_plan: bool) -> Vec<String> {
    if query_plan {
        vec![
            "id".to_string(),
            "parent".to_string(),
            "notused".to_string(),
            "detail".to_string(),
        ]
    } else {
        vec![
            "addr".to_string(),
            "opcode".to_string(),
            "p1".to_string(),
            "p2".to_string(),
            "p3".to_string(),
            "p4".to_string(),
            "p5".to_string(),
            "comment".to_string(),
        ]
    }
}

fn scan_detail(label: &str) -> Detail {
    Detail {
        opcode: "Rewind",
        table: label.to_string(),
        text: format!("SCAN {label}"),
    }
}

fn constant_detail() -> Detail {
    Detail {
        opcode: "Result",
        table: String::new(),
        text: "SCAN CONSTANT ROW".to_string(),
    }
}

fn command_detail(statement: &Statement) -> Detail {
    let text = match statement {
        Statement::CreateTable { name, .. } | Statement::CreateConstrainedTable { name, .. } => {
            format!("CREATE TABLE {name}")
        }
        Statement::CreateTableAs { name, .. } => format!("CREATE TABLE {name} AS ..."),
        Statement::DropTable { name, .. } => format!("DROP TABLE {name}"),
        Statement::CreateView { name, .. } => format!("CREATE VIEW {name}"),
        Statement::DropView { name, .. } => format!("DROP VIEW {name}"),
        Statement::CreateTrigger { name, .. } => format!("CREATE TRIGGER {name}"),
        Statement::DropTrigger { name, .. } => format!("DROP TRIGGER {name}"),
        Statement::CreateIndex { name, .. } => format!("CREATE INDEX {name}"),
        Statement::DropIndex { name, .. } => format!("DROP INDEX {name}"),
        Statement::AlterTable { name, .. } => format!("ALTER TABLE {name}"),
        Statement::Insert { table, .. } | Statement::InsertSelect { table, .. } => {
            format!("INSERT INTO {table}")
        }
        Statement::Update { table, .. } => format!("UPDATE {table}"),
        Statement::Delete { table, .. } => format!("DELETE FROM {table}"),
        Statement::Pragma { name, .. } => format!("PRAGMA {name}"),
        Statement::Analyze { table: Some(table) } => format!("ANALYZE {table}"),
        Statement::Analyze { table: None } => "ANALYZE".to_string(),
        Statement::Attach { name, .. } => format!("ATTACH {name}"),
        Statement::Detach { name } => format!("DETACH {name}"),
        Statement::Begin => "BEGIN".to_string(),
        Statement::Commit => "COMMIT".to_string(),
        Statement::Rollback => "ROLLBACK".to_string(),
        Statement::Savepoint(name) => format!("SAVEPOINT {name}"),
        Statement::ReleaseSavepoint(name) => format!("RELEASE {name}"),
        Statement::RollbackTo(name) => format!("ROLLBACK TO {name}"),
        _ => "COMMAND".to_string(),
    };
    Detail {
        opcode: "Result",
        table: String::new(),
        text,
    }
}

fn using_index(index: Option<&IndexInfo>, covering: bool) -> String {
    let kind = if covering { "COVERING INDEX" } else { "INDEX" };
    match index.and_then(|index| index.name.as_deref()) {
        Some(name) => format!("USING {kind} {name} "),
        None => format!("USING {kind} "),
    }
}

fn plan_description(
    label: &str,
    plan: &AccessPlan,
    index: Option<&IndexInfo>,
    covering: bool,
) -> Option<String> {
    match plan {
        AccessPlan::Scan => None,
        AccessPlan::Union { branches } => {
            let mut parts = Vec::new();
            for branch in branches {
                parts.push(plan_description(label, branch, None, false)?);
            }
            Some(parts.join(" OR "))
        }
        AccessPlan::Probe { columns, .. } => {
            let terms = columns
                .iter()
                .map(|column| format!("{column}=?"))
                .collect::<Vec<_>>()
                .join(" AND ");
            Some(format!(
                "SEARCH {label} {}({terms})",
                using_index(index, covering)
            ))
        }
        AccessPlan::Range {
            columns,
            range_column,
            lower,
            upper,
            ..
        } => {
            let mut terms: Vec<String> =
                columns.iter().map(|column| format!("{column}=?")).collect();
            if let Some((_, inclusive)) = lower {
                terms.push(format!(
                    "{range_column}{}?",
                    if *inclusive { ">=" } else { ">" }
                ));
            }
            if let Some((_, inclusive)) = upper {
                terms.push(format!(
                    "{range_column}{}?",
                    if *inclusive { "<=" } else { "<" }
                ));
            }
            let terms = terms.join(" AND ");
            Some(format!(
                "SEARCH {label} {}({terms})",
                using_index(index, covering)
            ))
        }
    }
}

fn search_detail(label: &str, choice: &AccessChoice, covering: bool) -> Detail {
    match plan_description(label, &choice.plan, choice.index.as_ref(), covering) {
        Some(text) => Detail {
            opcode: "SeekGE",
            table: label.to_string(),
            text,
        },
        None => scan_detail(label),
    }
}

fn main_table(catalog: &Catalog, table: &Table) -> bool {
    let key = table.name.to_ascii_lowercase();
    catalog.tables.contains_key(&key) && !catalog.temp.tables.contains_key(&key)
}

#[allow(clippy::too_many_arguments)]
fn plan_detail(
    catalog: &Catalog,
    table: &Table,
    label: &str,
    labels: &[String],
    allow_unqualified: bool,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
    covering_columns: Option<&BTreeSet<String>>,
    memory: bool,
) -> Detail {
    let choice = if memory {
        let stats = catalog.stats.get(&table.name.to_ascii_lowercase());
        let own_labels = [label.to_string()];
        plan::plan_table_indexes_details(
            table,
            &own_labels,
            allow_unqualified,
            predicate,
            bindings,
            stats,
        )
    } else {
        if !main_table(catalog, table) {
            return scan_detail(label);
        }
        plan::plan_access_details(
            catalog,
            table,
            labels,
            allow_unqualified,
            predicate,
            bindings,
        )
    };
    let covering = !memory
        && matches!(
            &choice.plan,
            AccessPlan::Probe { .. } | AccessPlan::Range { .. }
        )
        && covering_columns.is_some_and(|required| {
            choice
                .index
                .as_ref()
                .is_some_and(|index| plan::covering_index(index, table, required))
        });
    search_detail(label, &choice, covering)
}

fn join_detail(
    catalog: &Catalog,
    right: &Table,
    right_label: &str,
    on: Option<&Expr>,
    left_names: &[(std::rc::Rc<str>, std::rc::Rc<str>, crate::ast::Collation)],
    memory: bool,
) -> Detail {
    if memory || !main_table(catalog, right) {
        return scan_detail(right_label);
    }
    let Some(on) = on else {
        return scan_detail(right_label);
    };
    let pairs =
        crate::v2::disk_query::join_equality_pairs(on, right_label, &right.columns, left_names);
    let available: BTreeSet<String> = pairs
        .iter()
        .map(|(column, _)| column.to_ascii_lowercase())
        .collect();
    match plan::choose_equality_prefix(catalog, right, &available) {
        Some(columns) => {
            let terms = columns
                .iter()
                .map(|column| format!("{column}=?"))
                .collect::<Vec<_>>()
                .join(" AND ");
            Detail {
                opcode: "SeekGE",
                table: right_label.to_string(),
                text: format!("SEARCH {right_label} USING INDEX ({terms})"),
            }
        }
        None => scan_detail(right_label),
    }
}

fn describe_select(
    catalog: &Catalog,
    select: &crate::ast::Select,
    bindings: &Bindings<'_>,
    memory: bool,
    details: &mut Vec<Detail>,
) -> Result<()> {
    let Some(from) = &select.from else {
        details.push(constant_detail());
        return Ok(());
    };
    let reversed = if memory {
        None
    } else {
        plan::reverse_inner_join(catalog, from, select.where_clause.as_ref(), bindings)
    };
    let from = reversed.as_ref().unwrap_or(from);
    let table =
        crate::query::source_table(catalog, bindings, &from.name, from.arguments.as_deref())?;
    let label = crate::query::table_label(&from.name, &from.alias);
    let labels = vec![label.clone(), from.name.clone()];
    let predicate = if memory && !from.joins.is_empty() {
        None
    } else {
        select.where_clause.as_ref()
    };
    let covering_columns = if !memory && from.joins.is_empty() {
        crate::v2::plan::required_columns_for_covering(select, table, &label)
    } else {
        None
    };
    details.push(plan_detail(
        catalog,
        table,
        &label,
        &labels,
        from.joins.is_empty(),
        predicate,
        bindings,
        covering_columns.as_ref(),
        memory,
    ));
    let mut left_names = crate::exec::column_names(&label, &table.columns);
    for join in &from.joins {
        let right =
            crate::query::source_table(catalog, bindings, &join.table, join.arguments.as_deref())?;
        let right_label = crate::query::table_label(&join.table, &join.alias);
        details.push(join_detail(
            catalog,
            right,
            &right_label,
            join.on.as_ref(),
            &left_names,
            memory,
        ));
        left_names.extend(crate::exec::column_names(&right_label, &right.columns));
    }
    Ok(())
}

fn describe_dml(
    catalog: &Catalog,
    statement: &Statement,
    bindings: &Bindings<'_>,
    memory: bool,
    details: &mut Vec<Detail>,
) -> Result<()> {
    match statement {
        Statement::Update {
            table,
            alias,
            assignments,
            from,
            where_clause,
            order_by,
            ..
        } => {
            if catalog.dml_view(table).is_some() {
                details.push(command_detail(statement));
                return Ok(());
            }
            let definition = catalog.get_table(table)?;
            let label = alias.clone().unwrap_or_else(|| definition.name.clone());
            let mut binding = crate::validate::table_scope(definition, &label);
            let mut seen = BTreeSet::new();
            for (column, expr) in assignments {
                let position = definition
                    .column_index(column)
                    .ok_or_else(|| Error::new(format!("no such column: {column}")))?;
                if !seen.insert(position) {
                    return Err(Error::new(format!("duplicate assignment: {column}")));
                }
                crate::validate::expression(expr, &binding, false, bindings)?;
            }
            if let Some(from) = from {
                let source = crate::validate::source_scope(catalog, &Some(from.clone()), bindings)?;
                binding.entries.extend(source.entries);
            }
            if let Some(expr) = where_clause {
                crate::validate::expression(expr, &binding, false, bindings)?;
            }
            for order in order_by {
                crate::validate::expression(&order.expr, &binding, false, bindings)?;
            }
            if from.is_some() {
                details.push(scan_detail(&label));
            } else {
                let labels = vec![label.clone(), definition.name.clone()];
                details.push(plan_detail(
                    catalog,
                    definition,
                    &label,
                    &labels,
                    true,
                    where_clause.as_ref(),
                    bindings,
                    None,
                    memory,
                ));
            }
        }
        Statement::Delete {
            table,
            where_clause,
            order_by,
            ..
        } => {
            if catalog.dml_view(table).is_some() {
                details.push(command_detail(statement));
                return Ok(());
            }
            let definition = catalog.get_table(table)?;
            let label = definition.name.clone();
            let binding = crate::validate::table_scope(definition, &label);
            if let Some(expr) = where_clause {
                crate::validate::expression(expr, &binding, false, bindings)?;
            }
            for order in order_by {
                crate::validate::expression(&order.expr, &binding, false, bindings)?;
            }
            let labels = vec![label.clone(), table.clone()];
            details.push(plan_detail(
                catalog,
                definition,
                &label,
                &labels,
                true,
                where_clause.as_ref(),
                bindings,
                None,
                memory,
            ));
        }
        _ => {}
    }
    Ok(())
}

fn describe_statement(
    catalog: &Catalog,
    statement: &Statement,
    bindings: &Bindings<'_>,
    memory: bool,
    details: &mut Vec<Detail>,
) -> Result<()> {
    match statement {
        Statement::Select(select) => {
            crate::query::schema(statement, bindings)?;
            describe_select(catalog, select, bindings, memory, details)
        }
        Statement::CompoundSelect(compound) => {
            crate::query::schema(statement, bindings)?;
            for operand in &compound.operands {
                describe_select(catalog, operand, bindings, memory, details)?;
            }
            Ok(())
        }
        Statement::Values { .. } => {
            crate::query::schema(statement, bindings)?;
            details.push(constant_detail());
            Ok(())
        }
        Statement::Derived(query) => {
            crate::query::schema(statement, bindings)?;
            describe_statement(catalog, query, bindings, memory, details)
        }
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            let recursive = matches!(statement, Statement::WithRecursive { .. });
            if crate::query::is_read(statement) {
                crate::query::schema(statement, bindings)?;
            }
            crate::query::with_definitions(
                catalog,
                ctes,
                recursive,
                bindings,
                crate::QueryLimits::default(),
                |nested| {
                    for cte in ctes {
                        describe_statement(catalog, &cte.query, nested, memory, details)?;
                    }
                    describe_statement(catalog, body, nested, memory, details)
                },
            )
        }
        Statement::Update { .. } | Statement::Delete { .. } => {
            describe_dml(catalog, statement, bindings, memory, details)
        }
        other => {
            details.push(command_detail(other));
            Ok(())
        }
    }
}

/// Describe the chosen access path without executing the inner statement.
pub(crate) fn explain(
    catalog: &Catalog,
    statement: &Statement,
    query_plan: bool,
    bindings: &Bindings<'_>,
    bounded: bool,
) -> Result<QueryResult> {
    let memory = bindings.disk_context().is_none();
    let mut details = Vec::new();
    if let (Some(context), Statement::Select(select)) = (bindings.disk_context(), statement) {
        if !select.order_by.is_empty() && (bounded || select.limit.is_some()) {
            let plan = crate::exec::plan_select(catalog, select, bindings)?;
            if let Some((page, _)) = context.primary_page(select, &plan, bindings)? {
                let from = select.from.as_ref().expect("ordered source");
                let label = crate::query::table_label(&from.name, &from.alias);
                let access = if page.lower.is_some() || page.upper.is_some() {
                    "SEARCH"
                } else {
                    "SCAN"
                };
                let kind = if page.key_only {
                    "COVERING INDEX"
                } else {
                    "INDEX"
                };
                let order = if page.descending { "DESC" } else { "ASC" };
                details.push(Detail {
                    opcode: if page.descending { "SeekLE" } else { "SeekGE" },
                    text: format!("{access} {label} USING {kind} {} ({order})", page.index),
                    table: label,
                });
            }
        }
    }
    if details.is_empty() {
        describe_statement(catalog, statement, bindings, memory, &mut details)?;
    }
    let columns = columns(query_plan);
    let rows = if query_plan {
        details
            .iter()
            .enumerate()
            .map(|(id, detail)| {
                vec![
                    Value::Integer(id as i64),
                    Value::Integer(0),
                    Value::Integer(0),
                    Value::Text(detail.text.clone()),
                ]
            })
            .collect()
    } else {
        let mut rows = Vec::with_capacity(details.len() + 2);
        rows.push(vec![
            Value::Integer(0),
            Value::Text("Init".to_string()),
            Value::Integer(0),
            Value::Integer(0),
            Value::Integer(0),
            Value::Text(String::new()),
            Value::Text(String::new()),
            Value::Text("prepare plan".to_string()),
        ]);
        for (id, detail) in details.iter().enumerate() {
            rows.push(vec![
                Value::Integer(id as i64 + 1),
                Value::Text(detail.opcode.to_string()),
                Value::Integer(1),
                Value::Integer(0),
                Value::Integer(0),
                Value::Text(detail.table.clone()),
                Value::Text(String::new()),
                Value::Text(detail.text.clone()),
            ]);
        }
        rows.push(vec![
            Value::Integer(details.len() as i64 + 1),
            Value::Text("Halt".to_string()),
            Value::Integer(0),
            Value::Integer(0),
            Value::Integer(0),
            Value::Text(String::new()),
            Value::Text(String::new()),
            Value::Text("end of plan trace".to_string()),
        ]);
        rows
    };
    Ok(QueryResult::Select { columns, rows })
}
