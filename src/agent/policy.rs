//! Session policy compilation: declarative row filters, column hiding/masking,
//! write quotas, rate limits and audit support for agent sessions.
use super::wire::json_value;
use super::{denied, invalid, Failure, Policy, Reply};
use crate::ast::{BinaryOp, Expr, Select, Statement};
use crate::json::Json;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Compiled {
    filters: BTreeMap<String, Expr>,
    filter_sql: BTreeMap<String, String>,
    hidden_by_table: BTreeMap<String, Vec<String>>,
    hidden_names: BTreeSet<String>,
    masks: BTreeMap<String, Json>,
}

impl Compiled {
    pub(super) fn new(policy: &Policy) -> Reply<Self> {
        let mut compiled = Self {
            filters: BTreeMap::new(),
            filter_sql: BTreeMap::new(),
            hidden_by_table: BTreeMap::new(),
            hidden_names: BTreeSet::new(),
            masks: BTreeMap::new(),
        };
        for filter in &policy.row_filters {
            let table = filter.table.trim().to_ascii_lowercase();
            let predicate = filter.predicate.trim();
            if table.is_empty() || predicate.is_empty() {
                return Err(invalid("row filter requires a table and predicate"));
            }
            let sql = format!("SELECT * FROM \"{}\" WHERE {predicate}", table.replace('"', "\"\""));
            let parsed = crate::parser::parse_statements(&sql)
                .map_err(|error| Failure::new("sql_error", format!("invalid row filter: {error}")))?;
            let where_clause = match parsed.as_slice() {
                [Statement::Select(select)] => select.where_clause.clone(),
                _ => return Err(invalid("row filter must be one boolean predicate")),
            };
            let Some(where_clause) = where_clause else {
                return Err(invalid("row filter requires a predicate"));
            };
            compiled.filters.insert(table.clone(), where_clause);
            compiled.filter_sql.insert(table, predicate.to_string());
        }
        for column in &policy.column_policies {
            let table = column.table.trim().to_ascii_lowercase();
            let name = column.column.trim().to_ascii_lowercase();
            if table.is_empty() || name.is_empty() {
                return Err(invalid("column policy requires a table and column"));
            }
            compiled
                .hidden_by_table
                .entry(table)
                .or_default()
                .push(name.clone());
            match &column.mask {
                Some(value) => {
                    compiled.masks.insert(name, json_value(value)?);
                }
                None => {
                    compiled.hidden_names.insert(name);
                }
            }
        }
        Ok(compiled)
    }

    pub(super) fn hidden_for(&self, table: &str) -> &[String] {
        self.hidden_by_table
            .get(&table.to_ascii_lowercase())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(super) fn has_filter(&self, table: &str) -> bool {
        self.filters.contains_key(&table.to_ascii_lowercase())
    }

    pub(super) fn filter_negation(&self, table: &str) -> Option<String> {
        self.filter_sql
            .get(&table.to_ascii_lowercase())
            .map(|predicate| format!("NOT ({predicate})"))
    }

    pub(super) fn filter_tables(&self) -> Vec<String> {
        self.filter_sql.keys().cloned().collect()
    }

    pub(super) fn rewrite(&self, statement: &Statement) -> Option<Statement> {
        if self.filters.is_empty() {
            return None;
        }
        let mut statement = statement.clone();
        if self.rewrite_statement(&mut statement) {
            Some(statement)
        } else {
            None
        }
    }

    fn rewrite_statement(&self, statement: &mut Statement) -> bool {
        match statement {
            Statement::Select(select) => self.inject_select(select),
            Statement::CompoundSelect(compound) => {
                let mut changed = false;
                for operand in &mut compound.operands {
                    changed |= self.inject_select(operand);
                }
                changed
            }
            Statement::Derived(inner) => self.rewrite_statement(inner),
            Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
                let mut changed = false;
                for cte in ctes {
                    changed |= self.rewrite_statement(&mut cte.query);
                }
                changed | self.rewrite_statement(body)
            }
            Statement::Update {
                table,
                alias,
                where_clause,
                ..
            } => {
                let Some(filter) = self.filters.get(&table.to_ascii_lowercase()) else {
                    return false;
                };
                let label = alias
                    .clone()
                    .unwrap_or_else(|| crate::query::table_label(table, &None));
                let filter = qualify(filter, &label);
                *where_clause = Some(conjoin(where_clause.take(), filter));
                true
            }
            Statement::Delete {
                table,
                where_clause,
                ..
            } => {
                let Some(filter) = self.filters.get(&table.to_ascii_lowercase()) else {
                    return false;
                };
                let label = crate::query::table_label(table, &None);
                let filter = qualify(filter, &label);
                *where_clause = Some(conjoin(where_clause.take(), filter));
                true
            }
            _ => false,
        }
    }

    fn inject_select(&self, select: &mut Select) -> bool {
        let Some(from) = &select.from else {
            return false;
        };
        let mut filters = Vec::new();
        if let Some(filter) = self
            .filters
            .get(&bare_table(&from.name).to_ascii_lowercase())
        {
            let label = crate::query::table_label(&from.name, &from.alias);
            filters.push(qualify(filter, &label));
        }
        for join in &from.joins {
            if let Some(filter) = self
                .filters
                .get(&bare_table(&join.table).to_ascii_lowercase())
            {
                let label = crate::query::table_label(&join.table, &join.alias);
                filters.push(qualify(filter, &label));
            }
        }
        if filters.is_empty() {
            return false;
        }
        let mut where_clause = select.where_clause.take();
        for filter in filters {
            where_clause = Some(conjoin(where_clause, filter));
        }
        select.where_clause = where_clause;
        true
    }

    pub(super) fn check_write(&self, statement: &Statement) -> Reply<()> {
        match statement {
            Statement::Insert {
                table, columns, ..
            }
            | Statement::InsertSelect {
                table, columns, ..
            } => {
                let hidden = self.hidden_for(table);
                if hidden.is_empty() {
                    return Ok(());
                }
                if columns.is_empty() {
                    return Err(denied(
                        "INSERT must name only visible columns when columns are hidden",
                    ));
                }
                if columns.iter().any(|column| {
                    hidden
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(column))
                }) {
                    return Err(denied("column is hidden by policy"));
                }
                Ok(())
            }
            Statement::Update {
                table, assignments, ..
            } => {
                let hidden = self.hidden_for(table);
                if hidden.iter().any(|name| {
                    assignments
                        .iter()
                        .any(|(column, _)| column.eq_ignore_ascii_case(name))
                }) {
                    return Err(denied("column is hidden by policy"));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(super) fn apply_result(&self, result: &mut Json) {
        if self.hidden_names.is_empty() && self.masks.is_empty() {
            return;
        }
        let Json::Object(fields) = result else {
            return;
        };
        let Some(column_index) = fields.iter().position(|(key, _)| key == "columns") else {
            return;
        };
        let names = match &fields[column_index].1 {
            Json::Array(items) => items
                .iter()
                .filter_map(|item| match item {
                    Json::String(name) => Some(name.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => return,
        };
        let mut keep = Vec::new();
        let mut masks = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let lower = name.to_ascii_lowercase();
            if self.hidden_names.contains(&lower) {
                continue;
            }
            keep.push(index);
            masks.push(self.masks.get(&lower).cloned());
        }
        fields[column_index].1 = Json::Array(
            keep.iter()
                .map(|&index| Json::String(names[index].clone()))
                .collect(),
        );
        if let Some(row_index) = fields.iter().position(|(key, _)| key == "rows") {
            if let Json::Array(rows) = &mut fields[row_index].1 {
                for row in rows {
                    let Json::Array(cells) = row else {
                        continue;
                    };
                    let mut filtered = Vec::with_capacity(keep.len());
                    for (slot, &index) in keep.iter().enumerate() {
                        let mut cell = cells.get(index).cloned().unwrap_or(Json::Null);
                        if let Some(Some(mask)) = masks.get(slot) {
                            cell = mask.clone();
                        }
                        filtered.push(cell);
                    }
                    *cells = filtered;
                }
            }
        }
    }
}

fn bare_table(name: &str) -> &str {
    let lower = name;
    if let Some((schema, table)) = lower.split_once('.') {
        if schema.eq_ignore_ascii_case("main") || schema.eq_ignore_ascii_case("temp") {
            return table;
        }
    }
    name
}

fn conjoin(existing: Option<Expr>, filter: Expr) -> Expr {
    match existing {
        Some(existing) => Expr::Binary {
            left: Box::new(existing),
            op: BinaryOp::And,
            right: Box::new(filter),
        },
        None => filter,
    }
}

fn qualify(expr: &Expr, label: &str) -> Expr {
    let mut expr = expr.clone();
    qualify_expr(&mut expr, label);
    expr
}

fn qualify_expr(expr: &mut Expr, label: &str) {
    match expr {
        Expr::Column { table, .. } => {
            if table.is_none() {
                *table = Some(label.to_string());
            }
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => qualify_expr(expr, label),
        Expr::Binary { left, right, .. }
        | Expr::Is { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        }
        | Expr::Glob {
            expr: left,
            pattern: right,
            ..
        } => {
            qualify_expr(left, label);
            qualify_expr(right, label);
        }
        Expr::Function { args, filter, .. } => {
            for arg in args {
                qualify_expr(arg, label);
            }
            if let Some(filter) = filter {
                qualify_expr(filter, label);
            }
        }
        Expr::Window(window) => {
            for arg in &mut window.args {
                qualify_expr(arg, label);
            }
            if let Some(filter) = &mut window.filter {
                qualify_expr(filter, label);
            }
            for partition in &mut window.partition_by {
                qualify_expr(partition, label);
            }
            for order in &mut window.order_by {
                qualify_expr(&mut order.expr, label);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            qualify_expr(expr, label);
            qualify_expr(low, label);
            qualify_expr(high, label);
        }
        Expr::InList { expr, list, .. } => {
            qualify_expr(expr, label);
            for item in list {
                qualify_expr(item, label);
            }
        }
        Expr::InSubquery { expr, .. } => qualify_expr(expr, label),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(operand) = operand {
                qualify_expr(operand, label);
            }
            for (when, then) in branches {
                qualify_expr(when, label);
                qualify_expr(then, label);
            }
            if let Some(else_expr) = else_expr {
                qualify_expr(else_expr, label);
            }
        }
        Expr::ScalarSubquery(_) | Expr::Exists(_) | Expr::Parameter(_) | Expr::Literal(_)
        | Expr::Star => {}
    }
}
