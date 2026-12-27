//! Structured query analysis: plans with estimates, actuals and costs,
//! per-statement counters and index advice derived from predicates.
use crate::ast::{BinaryOp, Expr, Select, Statement, TableRef};
use crate::catalog::{Catalog, Table};
use crate::error::{Error, Result};
use crate::json::{render_compact, Json};
use crate::params::Bindings;
use crate::storage::io::io_counters;
use crate::storage::pager::cache_counters;
use crate::v2::disk::Snapshot;
use crate::v2::disk_query::DiskRead;
use crate::{QueryResult, Value};
use std::collections::BTreeMap;

/// One access-path step from the chosen query plan.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanStep {
    pub id: usize,
    /// Access-path description without the trailing estimate/actual suffix.
    pub detail: String,
    pub table: Option<String>,
    pub estimated_rows: Option<u64>,
    pub actual_rows: Option<u64>,
    /// Planner cost estimate for this step when the planner exposes one.
    pub cost: Option<f64>,
}

/// Per-statement execution counters. Page, cache and spill values are deltas
/// measured around the analyzed statement on the current connection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryCounters {
    pub pages_read: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub rows_scanned: u64,
    pub rows_returned: u64,
    pub bytes_spilled: u64,
    pub work_steps: u64,
}

/// A suggested index derived from equality, range, IN or join predicates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexSuggestion {
    pub table: String,
    pub columns: Vec<String>,
    pub reason: String,
    /// Ready-to-review `CREATE INDEX` statement.
    pub statement: String,
}

/// Structured analysis result returned by `Database::analyze_query` and the
/// agent `analyze` operation.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryAnalysis {
    pub commit_seq: u64,
    pub plan: Vec<PlanStep>,
    pub counters: QueryCounters,
    pub suggestions: Vec<IndexSuggestion>,
}

impl QueryAnalysis {
    /// Compact JSON representation of the analysis.
    pub fn to_json_string(&self) -> String {
        render_compact(&self.json())
    }
    pub(crate) fn json(&self) -> Json {
        let plan = self
            .plan
            .iter()
            .map(|step| {
                object(vec![
                    ("id", Json::Int(step.id as i64)),
                    ("detail", Json::String(step.detail.clone())),
                    (
                        "table",
                        step.table
                            .as_ref()
                            .map(|name| Json::String(name.clone()))
                            .unwrap_or(Json::Null),
                    ),
                    (
                        "estimated_rows",
                        step.estimated_rows
                            .map(|n| Json::Int(n.min(i64::MAX as u64) as i64))
                            .unwrap_or(Json::Null),
                    ),
                    (
                        "actual_rows",
                        step.actual_rows
                            .map(|n| Json::Int(n.min(i64::MAX as u64) as i64))
                            .unwrap_or(Json::Null),
                    ),
                    (
                        "cost",
                        step.cost
                            .filter(|cost| cost.is_finite())
                            .map(Json::Real)
                            .unwrap_or(Json::Null),
                    ),
                ])
            })
            .collect();
        let counters = object(vec![
            ("pages_read", count(self.counters.pages_read)),
            ("cache_hits", count(self.counters.cache_hits)),
            ("cache_misses", count(self.counters.cache_misses)),
            ("rows_scanned", count(self.counters.rows_scanned)),
            ("rows_returned", count(self.counters.rows_returned)),
            ("bytes_spilled", count(self.counters.bytes_spilled)),
            ("work_steps", count(self.counters.work_steps)),
        ]);
        let suggestions = self
            .suggestions
            .iter()
            .map(|suggestion| {
                object(vec![
                    ("table", Json::String(suggestion.table.clone())),
                    (
                        "columns",
                        Json::Array(
                            suggestion
                                .columns
                                .iter()
                                .map(|column| Json::String(column.clone()))
                                .collect(),
                        ),
                    ),
                    ("reason", Json::String(suggestion.reason.clone())),
                    ("statement", Json::String(suggestion.statement.clone())),
                ])
            })
            .collect();
        object(vec![
            ("commit_seq", Json::String(self.commit_seq.to_string())),
            ("plan", Json::Array(plan)),
            ("counters", counters),
            ("suggestions", Json::Array(suggestions)),
        ])
    }
}

fn count(value: u64) -> Json {
    Json::Int(value.min(i64::MAX as u64) as i64)
}

fn object(fields: Vec<(&str, Json)>) -> Json {
    Json::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

pub(crate) fn analyze_bound(
    snapshot: &Snapshot,
    statement: &Statement,
    bindings: &Bindings<'_>,
) -> Result<QueryAnalysis> {
    if matches!(statement, Statement::Explain { .. }) {
        return Err(Error::new("analyze expects a query, not EXPLAIN"));
    }
    if !crate::query::is_read(statement) {
        return Err(Error::new(
            "expected one SELECT, WITH query or VALUES statement",
        ));
    }
    let (hits_before, misses_before) = cache_counters();
    let io_before = io_counters();
    let spill_before = snapshot.spill_total_bytes();
    let (result, work_steps) = snapshot
        .execute_counted(statement, bindings)
        .map_err(|error| Error::new(error.message))?;
    let (hits_after, misses_after) = cache_counters();
    let io_after = io_counters();
    let spill_after = snapshot.spill_total_bytes();
    let rows_returned = match &result {
        QueryResult::Select { rows, .. } => rows.len() as u64,
        _ => 0,
    };
    let mut counters = QueryCounters {
        pages_read: io_after.read_ops.saturating_sub(io_before.read_ops),
        cache_hits: hits_after.saturating_sub(hits_before),
        cache_misses: misses_after.saturating_sub(misses_before),
        rows_scanned: 0,
        rows_returned,
        bytes_spilled: spill_after.saturating_sub(spill_before),
        work_steps,
    };
    let explain = Statement::Explain {
        query_plan: true,
        statement: Box::new(statement.clone()),
    };
    let (explain_result, _) = snapshot
        .execute_counted(&explain, bindings)
        .map_err(|error| Error::new(error.message))?;
    let QueryResult::Select { rows, .. } = explain_result else {
        return Err(Error::new("EXPLAIN did not return plan rows"));
    };
    let costs =
        crate::explain::step_costs(snapshot.catalog(), statement, bindings).unwrap_or_default();
    let mut plan = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() < 4 {
            continue;
        }
        let id = match &row[0] {
            Value::Integer(id) => *id as usize,
            _ => plan.len(),
        };
        let raw = match &row[3] {
            Value::Text(text) => text.clone(),
            _ => String::new(),
        };
        let (detail, estimated_rows, actual_rows) = split_actuals(&raw);
        if let Some(actual) = actual_rows {
            counters.rows_scanned = counters.rows_scanned.saturating_add(actual);
        }
        let table = detail_table(&detail);
        let cost = costs
            .iter()
            .find(|(text, _)| *text == detail)
            .and_then(|(_, cost)| *cost)
            .or_else(|| estimated_rows.map(|rows| rows as f64));
        plan.push(PlanStep {
            id,
            detail,
            table,
            estimated_rows,
            actual_rows,
            cost,
        });
    }
    let mut suggestions = BTreeMap::new();
    collect_suggestions(snapshot.catalog(), statement, &mut suggestions);
    Ok(QueryAnalysis {
        commit_seq: snapshot.commit_seq(),
        plan,
        counters,
        suggestions: suggestions.into_values().collect(),
    })
}

fn split_actuals(text: &str) -> (String, Option<u64>, Option<u64>) {
    const SUFFIX: &str = " (estimated rows=";
    let Some(position) = text.rfind(SUFFIX) else {
        return (text.to_string(), None, None);
    };
    let rest = &text[position + SUFFIX.len()..];
    let Some((estimated, actual)) = rest.split_once(", actual rows=") else {
        return (text.to_string(), None, None);
    };
    (
        text[..position].to_string(),
        estimated.parse().ok(),
        actual.trim_end_matches(')').parse().ok(),
    )
}

fn detail_table(detail: &str) -> Option<String> {
    let mut words = detail.split_whitespace();
    let first = words.next()?;
    if !matches!(first, "SCAN" | "SEARCH") {
        return None;
    }
    let table = words.next()?;
    if matches!(table, "CONSTANT" | "TABLE" | "USING") {
        return None;
    }
    Some(table.to_string())
}

fn collect_suggestions(
    catalog: &Catalog,
    statement: &Statement,
    out: &mut BTreeMap<(String, Vec<String>), IndexSuggestion>,
) {
    match statement {
        Statement::Select(select) => suggest_select(catalog, select, out),
        Statement::CompoundSelect(compound) => {
            for operand in &compound.operands {
                suggest_select(catalog, operand, out);
            }
        }
        Statement::Derived(query) => collect_suggestions(catalog, query, out),
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            for cte in ctes {
                collect_suggestions(catalog, &cte.query, out);
            }
            collect_suggestions(catalog, body, out);
        }
        Statement::Values { .. } => {}
        _ => {}
    }
}

struct Source<'a> {
    label: String,
    name: String,
    table: Option<&'a Table>,
}

#[derive(Default)]
struct Predicates {
    equality: Vec<String>,
    range: Vec<String>,
}

fn suggest_select(
    catalog: &Catalog,
    select: &Select,
    out: &mut BTreeMap<(String, Vec<String>), IndexSuggestion>,
) {
    let Some(from) = &select.from else {
        return;
    };
    let mut sources = Vec::new();
    if let Some(source) = resolve_source(catalog, from) {
        sources.push(source);
    }
    for join in &from.joins {
        let table_ref = TableRef {
            name: join.table.clone(),
            arguments: join.arguments.clone(),
            alias: join.alias.clone(),
            joins: Vec::new(),
        };
        if let Some(source) = resolve_source(catalog, &table_ref) {
            sources.push(source);
        }
    }
    if sources.iter().all(|source| source.table.is_none()) {
        return;
    }
    let mut predicates: BTreeMap<String, Predicates> = BTreeMap::new();
    if let Some(where_clause) = &select.where_clause {
        collect_predicate_expr(where_clause, &sources, &mut predicates);
    }
    for join in &from.joins {
        if let Some(on) = &join.on {
            collect_predicate_expr(on, &sources, &mut predicates);
        }
    }
    let tables: BTreeMap<String, &Table> = sources
        .iter()
        .filter_map(|source| {
            source
                .table
                .map(|table| (source.name.to_ascii_lowercase(), table))
        })
        .collect();
    if tables.is_empty() {
        return;
    }
    for (key, collected) in predicates {
        let Some(table) = tables.get(&key) else {
            continue;
        };
        let mut columns: Vec<String> = collected.equality.into_iter().take(2).collect();
        if columns.len() < 3 {
            if let Some(range) = collected.range.into_iter().next() {
                if !columns.iter().any(|c| c.eq_ignore_ascii_case(&range)) {
                    columns.push(range);
                }
            }
        }
        if columns.is_empty() {
            continue;
        }
        let Some(first) = columns.first() else {
            continue;
        };
        if leading_indexed(table, first) {
            continue;
        }
        let quoted_table = quote_ident(&table.name);
        let quoted_columns = columns
            .iter()
            .map(|column| quote_ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        let index_name = format!(
            "idx_{}_{}",
            table.name.to_ascii_lowercase(),
            columns
                .iter()
                .map(|column| column.to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join("_")
        );
        let reason = format!(
            "predicate on {}.{} is not covered by an existing index",
            table.name, first
        );
        let statement = format!("CREATE INDEX {index_name} ON {quoted_table} ({quoted_columns})");
        let key = (
            table.name.to_ascii_lowercase(),
            columns.iter().map(|c| c.to_ascii_lowercase()).collect(),
        );
        out.entry(key).or_insert_with(|| IndexSuggestion {
            table: table.name.clone(),
            columns,
            reason,
            statement,
        });
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn resolve_source<'a>(catalog: &'a Catalog, table_ref: &TableRef) -> Option<Source<'a>> {
    if table_ref.arguments.is_some() {
        return Some(Source {
            label: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| table_ref.name.clone()),
            name: table_ref.name.clone(),
            table: None,
        });
    }
    let key = table_ref.name.to_ascii_lowercase();
    let key = key.strip_prefix("main.").unwrap_or(&key);
    let table = catalog.tables.get(key)?;
    Some(Source {
        label: table_ref
            .alias
            .clone()
            .unwrap_or_else(|| table.name.clone()),
        name: table.name.clone(),
        table: Some(table),
    })
}

fn collect_predicate_expr(
    expr: &Expr,
    sources: &[Source<'_>],
    predicates: &mut BTreeMap<String, Predicates>,
) {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            collect_predicate_expr(left, sources, predicates);
            collect_predicate_expr(right, sources, predicates);
        }
        Expr::Binary { left, op, right } => {
            let (column, equality) = match (is_column(left), is_column(right)) {
                (Some(column), None) if is_constant(right) => (column, matches!(op, BinaryOp::Eq)),
                (None, Some(column)) if is_constant(left) => (column, matches!(op, BinaryOp::Eq)),
                _ => return,
            };
            let range = matches!(
                op,
                BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
            );
            if !equality && !range {
                return;
            }
            if let Some((table, name)) = resolve_column(column, sources) {
                let entry = predicates
                    .entry(table.name.to_ascii_lowercase())
                    .or_default();
                if equality {
                    push_unique(&mut entry.equality, &name);
                } else {
                    push_unique(&mut entry.range, &name);
                }
            }
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } if !list.is_empty() && list.iter().all(is_constant) => {
            if let Some(column) = is_column(expr) {
                if let Some((table, name)) = resolve_column(column, sources) {
                    push_unique(
                        &mut predicates
                            .entry(table.name.to_ascii_lowercase())
                            .or_default()
                            .equality,
                        &name,
                    );
                }
            }
        }
        Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } if is_constant(low) && is_constant(high) => {
            if let Some(column) = is_column(expr) {
                if let Some((table, name)) = resolve_column(column, sources) {
                    push_unique(
                        &mut predicates
                            .entry(table.name.to_ascii_lowercase())
                            .or_default()
                            .range,
                        &name,
                    );
                }
            }
        }
        _ => {}
    }
}

fn push_unique(target: &mut Vec<String>, value: &str) {
    if !target.iter().any(|item| item.eq_ignore_ascii_case(value)) {
        target.push(value.to_string());
    }
}

fn is_column(expr: &Expr) -> Option<(&Option<String>, &str)> {
    match expr {
        Expr::Column { table, name } => Some((table, name)),
        _ => None,
    }
}

fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) => true,
        Expr::Unary {
            op: crate::ast::UnaryOp::Neg,
            expr,
        } => matches!(expr.as_ref(), Expr::Literal(_) | Expr::Parameter(_)),
        _ => false,
    }
}

fn resolve_column<'a>(
    column: (&Option<String>, &str),
    sources: &[Source<'a>],
) -> Option<(&'a Table, String)> {
    let (qualifier, name) = column;
    if let Some(qualifier) = qualifier {
        let source = sources.iter().find(|source| {
            source.label.eq_ignore_ascii_case(qualifier)
                || source.name.eq_ignore_ascii_case(qualifier)
        })?;
        let table = source.table?;
        let index = table.column_index(name)?;
        if table.columns[index].hidden {
            return None;
        }
        return Some((table, table.columns[index].name.clone()));
    }
    let mut found = None;
    for source in sources {
        let Some(table) = source.table else {
            continue;
        };
        if let Some(index) = table.column_index(name) {
            if table.columns[index].hidden {
                continue;
            }
            if found.is_some() {
                return None;
            }
            found = Some((table, table.columns[index].name.clone()));
        }
    }
    found
}

fn leading_indexed(table: &Table, column: &str) -> bool {
    if table
        .columns
        .iter()
        .any(|candidate| candidate.primary_key && candidate.name.eq_ignore_ascii_case(column))
    {
        return true;
    }
    if table.indexes.values().any(|index| {
        index.where_clause.is_none()
            && index.keys.first().is_some_and(|key| {
                matches!(&key.expr, Expr::Column { table: None, name } if name.eq_ignore_ascii_case(column))
            })
    }) {
        return true;
    }
    false
}
