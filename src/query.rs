//! Lexical read-query contexts over borrowed catalog tables and owned results.

pub mod batch;
pub mod bind;
pub mod budget;
pub mod cursor;
pub mod operator;
pub use batch::{Batch, Column, ColumnData, MAX_BATCH_ROWS};
pub use budget::{Budget, Reservation};
pub use cursor::{scan, scan_source, CatalogSource, Cursor, CursorLimits};

use crate::ast::{ColumnDef, CommonTableExpr, Expr, SelectItem, Statement};
use crate::catalog::{Catalog, Table};
use crate::eval::{eval_expr_bound, Scope};
use crate::exec::{self, QueryResult};
use crate::params::Bindings;
use crate::query_limits::QueryLimits;
use crate::{DataType, Error, Result, Row, Value};
use std::collections::{BTreeMap, HashSet};

pub(crate) struct Context<'a> {
    catalog: &'a Catalog,
    parent: Option<&'a Context<'a>>,
    outer: Option<&'a Scope>,
    outer_barrier: bool,
    // None deliberately hides self/forward CTE references, including names
    // which also occur in the persistent catalog or an enclosing WITH.
    tables: BTreeMap<String, Option<Table>>,
    limits: QueryLimits,
    depth: usize,
}

impl<'a> Context<'a> {
    fn child(parent: &'a Context<'a>, outer: Option<&'a Scope>) -> Result<Self> {
        if parent.depth >= 64 {
            return Err(Error::new("query nesting exceeds depth limit of 64"));
        }
        Ok(Self {
            catalog: parent.catalog,
            parent: Some(parent),
            outer,
            outer_barrier: false,
            tables: BTreeMap::new(),
            limits: parent.limits,
            depth: parent.depth + 1,
        })
    }
}

pub(crate) fn table<'a>(
    cat: &'a Catalog,
    bindings: &'a Bindings<'_>,
    name: &str,
) -> Result<&'a Table> {
    let mut context = bindings.query_context();
    while let Some(current) = context {
        if let Some(table) = current.tables.get(&name.to_ascii_lowercase()) {
            return table
                .as_ref()
                .ok_or_else(|| Error::new(format!("recursive or forward CTE reference: {name}")));
        }
        context = current.parent;
    }
    if let Some(context) = bindings.disk_context() {
        return context.table(name);
    }
    cat.get_table(name)
}

fn local_column(scope: &Scope, table: Option<&str>, name: &str) -> Result<Option<Value>> {
    let mut matches = scope.entries.iter().filter(|(label, column, _)| {
        column.eq_ignore_ascii_case(name)
            && table.is_none_or(|table| table.eq_ignore_ascii_case(label))
    });
    let first = matches.next();
    if matches.next().is_some() {
        return Err(Error::new(format!("ambiguous column: {name}")));
    }
    if let Some((_, _, value)) = first {
        return Ok(Some(value.clone()));
    }
    if table.is_some_and(|table| {
        scope
            .entries
            .iter()
            .any(|(label, _, _)| label.eq_ignore_ascii_case(table))
    }) {
        return Err(Error::new(format!(
            "no such column: {}.{name}",
            table.unwrap()
        )));
    }
    Ok(None)
}

pub(crate) fn column(
    scope: &Scope,
    table: Option<&str>,
    name: &str,
    bindings: &Bindings<'_>,
) -> Result<Value> {
    if let Some(value) = local_column(scope, table, name)? {
        return Ok(value);
    }
    let mut context = bindings.query_context();
    while let Some(current) = context {
        if let Some(outer) = current.outer {
            if let Some(value) = local_column(outer, table, name)? {
                return Ok(value);
            }
        }
        if current.outer_barrier {
            break;
        }
        context = current.parent;
    }
    scope.get(table, name)
}

pub(crate) fn execute(
    cat: &Catalog,
    statement: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
) -> Result<QueryResult> {
    crate::params::preflight(statement, bindings)?;
    let context = Context {
        catalog: cat,
        parent: bindings.query_context(),
        outer: None,
        outer_barrier: false,
        tables: BTreeMap::new(),
        limits,
        depth: 0,
    };
    let bound = Bindings::Query {
        bindings,
        context: &context,
    };
    // Bind every nested query before executing any expression or source.
    schema(statement, &bound)?;
    run(statement, &bound)
}

/// Install an immutable statement-start snapshot for DML expression queries.
/// The caller stages mutations separately and publishes after this returns.
pub(crate) fn with_catalog<T>(
    cat: &Catalog,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    action: impl FnOnce(&Bindings<'_>) -> Result<T>,
) -> Result<T> {
    let context = Context {
        catalog: cat,
        parent: bindings.query_context(),
        outer: None,
        outer_barrier: false,
        tables: BTreeMap::new(),
        limits,
        depth: 0,
    };
    let bound = Bindings::Query {
        bindings,
        context: &context,
    };
    action(&bound)
}

/// Retain the lexical table chain while installing one row scope or a
/// nonlateral derived-source barrier for a storage-backed query.
pub(crate) fn with_outer<T>(
    bindings: &Bindings<'_>,
    outer: Option<&Scope>,
    barrier: bool,
    action: impl FnOnce(&Bindings<'_>) -> Result<T>,
) -> Result<T> {
    let parent = bindings
        .query_context()
        .ok_or_else(|| Error::new("query context is unavailable"))?;
    let mut context = Context::child(parent, outer)?;
    context.outer_barrier = barrier;
    let bound = Bindings::Query {
        bindings,
        context: &context,
    };
    action(&bound)
}

pub(crate) fn contains_subquery(statement: &Statement) -> bool {
    if matches!(statement, Statement::InsertSelect { .. }) {
        return true;
    }
    let mut roots = Vec::new();
    crate::params::statement_roots(statement, &mut roots);
    while let Some(expr) = roots.pop() {
        if matches!(
            expr,
            Expr::ScalarSubquery(_) | Expr::Exists(_) | Expr::InSubquery { .. }
        ) {
            return true;
        }
        roots.extend(crate::validate::children(expr));
    }
    false
}

pub(crate) fn is_read(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_) | Statement::CompoundSelect(_) => true,
        Statement::Derived(query) => is_read(query),
        Statement::With { ctes, body } => {
            ctes.iter().all(|cte| is_read(&cte.query)) && is_read(body)
        }
        _ => false,
    }
}

/// Materialize a WITH's read definitions, then invoke the mutation callback
/// while the borrowed statement-start catalog and lexical tables stay alive.
pub(crate) fn with_definitions<T>(
    cat: &Catalog,
    ctes: &[CommonTableExpr],
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    action: impl FnOnce(&Bindings<'_>) -> Result<T>,
) -> Result<T> {
    with_catalog(cat, bindings, limits, |bound| {
        let parent = bound.query_context().unwrap();
        let mut child = Context::child(parent, None)?;
        reserve_names(&mut child, ctes)?;
        for cte in ctes {
            let columns = {
                let nested = Bindings::Query {
                    bindings: bound,
                    context: &child,
                };
                schema(&cte.query, &nested)?
            };
            child.tables.insert(
                cte.name.to_ascii_lowercase(),
                Some(materialized(cte, columns, Vec::new())?),
            );
        }
        reserve_materialization(&mut child, ctes, bound)?;
        let nested = Bindings::Query {
            bindings: bound,
            context: &child,
        };
        action(&nested)
    })
}

fn reserve_materialization(
    child: &mut Context<'_>,
    ctes: &[CommonTableExpr],
    bindings: &Bindings<'_>,
) -> Result<()> {
    // Schema-only definitions above are replaced in order; hide every forward
    // definition again before any query can evaluate a reference.
    for cte in ctes {
        child.tables.insert(cte.name.to_ascii_lowercase(), None);
    }
    let mut bytes = 0usize;
    let mut count = 0usize;
    for cte in ctes {
        let result = {
            let bound = Bindings::Query {
                bindings,
                context: child,
            };
            run(&cte.query, &bound)?
        };
        let QueryResult::Select { columns, rows } = result else {
            return Err(Error::new("CTE requires a read query"));
        };
        for row in &rows {
            bindings.step(1)?;
            count = count.saturating_add(1);
            bytes = row.iter().fold(bytes, |bytes, value| {
                bytes.saturating_add(value.payload_bytes())
            });
            if count > child.limits.max_intermediate_rows
                || bytes > child.limits.max_intermediate_bytes
            {
                return Err(Error::new("CTE materialization limit exceeded"));
            }
        }
        child.tables.insert(
            cte.name.to_ascii_lowercase(),
            Some(materialized(cte, columns, rows)?),
        );
    }
    Ok(())
}

pub(crate) fn insert_statement(
    cat: &Catalog,
    table: &str,
    columns: &[String],
    query: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
) -> Result<Statement> {
    crate::params::preflight(query, bindings)?;
    let target = cat.get_table(table)?;
    let width = if columns.is_empty() {
        target.columns.len()
    } else {
        columns.len()
    };
    crate::catalog::resolve_columns(&target.columns, columns)?;
    let mut seen = HashSet::new();
    if columns
        .iter()
        .any(|column| !seen.insert(column.to_ascii_lowercase()))
    {
        return Err(Error::new("duplicate INSERT target column"));
    }
    let rows = with_catalog(cat, bindings, limits, |bound| {
        let output = schema(query, bound)?;
        if width != output.len() {
            return Err(Error::new(
                "INSERT query width does not match target columns",
            ));
        }
        let QueryResult::Select { rows, .. } = run(query, bound)? else {
            return Err(Error::new("INSERT source requires a read query"));
        };
        Ok(rows)
    })?;
    Ok(Statement::Insert {
        table: table.into(),
        columns: columns.to_vec(),
        rows: rows
            .into_iter()
            .map(|row| row.into_iter().map(Expr::Literal).collect())
            .collect(),
    })
}

fn run(statement: &Statement, bindings: &Bindings<'_>) -> Result<QueryResult> {
    bindings.step(1)?;
    let context = bindings
        .query_context()
        .ok_or_else(|| Error::new("query context is unavailable"))?;
    match statement {
        Statement::Derived(query) => {
            let mut child = Context::child(context, None)?;
            child.outer_barrier = true;
            let bound = Bindings::Query {
                bindings,
                context: &child,
            };
            run(query, &bound)
        }
        Statement::Select(select) => {
            exec::select_rows(context.catalog, select, bindings, context.limits)
        }
        Statement::CompoundSelect(select) => {
            crate::compound::select_rows(context.catalog, select, bindings, context.limits)
        }
        Statement::With { ctes, body } => {
            let mut child = Context::child(context, None)?;
            reserve_names(&mut child, ctes)?;
            reserve_materialization(&mut child, ctes, bindings)?;
            let bound = Bindings::Query {
                bindings,
                context: &child,
            };
            run(body, &bound)
        }
        _ => Err(Error::new("subquery and WITH bodies must be read queries")),
    }
}

fn reserve_names(context: &mut Context<'_>, ctes: &[CommonTableExpr]) -> Result<()> {
    for cte in ctes {
        let name = cte.name.to_ascii_lowercase();
        if name.is_empty() || context.tables.insert(name.clone(), None).is_some() {
            return Err(Error::new(format!("duplicate or empty CTE name: {name}")));
        }
    }
    Ok(())
}

pub(crate) fn materialized(
    cte: &CommonTableExpr,
    mut names: Vec<String>,
    rows: Vec<Row>,
) -> Result<Table> {
    if !cte.columns.is_empty() {
        if cte.columns.len() != names.len() {
            return Err(Error::new(
                "CTE column alias count does not match query width",
            ));
        }
        names.clone_from(&cte.columns);
    }
    let mut seen = HashSet::new();
    let mut columns = Vec::with_capacity(names.len());
    for name in names {
        if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
            return Err(Error::new(
                "CTE/derived output names must be nonempty and unique; provide aliases",
            ));
        }
        columns.push(ColumnDef {
            name,
            data_type: DataType::Text,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
        });
    }
    Ok(Table {
        name: cte.name.clone(),
        columns,
        rows,
        indexes: BTreeMap::new(),
    })
}

pub(crate) fn schema(statement: &Statement, bindings: &Bindings<'_>) -> Result<Vec<String>> {
    bindings.step(1)?;
    let context = bindings
        .query_context()
        .ok_or_else(|| Error::new("query context is unavailable"))?;
    match statement {
        Statement::Derived(query) => {
            let mut child = Context::child(context, None)?;
            child.outer_barrier = true;
            let bound = Bindings::Query {
                bindings,
                context: &child,
            };
            schema(query, &bound)
        }
        Statement::Select(select) => {
            Ok(exec::plan_select(context.catalog, select, bindings)?.names)
        }
        Statement::CompoundSelect(compound) => {
            if compound.operands.len() < 2
                || compound.operators.len() + 1 != compound.operands.len()
            {
                return Err(Error::new("invalid compound query"));
            }
            let mut columns = None;
            for operand in &compound.operands {
                if !operand.order_by.is_empty()
                    || operand.limit.is_some()
                    || operand.offset.is_some()
                {
                    return Err(Error::new("compound operands cannot have local tails"));
                }
                let names = exec::plan_select(context.catalog, operand, bindings)?.names;
                if columns
                    .as_ref()
                    .is_some_and(|columns: &Vec<String>| columns.len() != names.len())
                {
                    return Err(Error::new(
                        "compound SELECT operands have unequal output width",
                    ));
                }
                columns.get_or_insert(names);
            }
            let columns = columns.unwrap();
            for order in &compound.order_by {
                let Expr::Column { table: None, name } = &order.expr else {
                    return Err(Error::new(
                        "compound ORDER BY requires an unqualified output name or alias",
                    ));
                };
                if columns
                    .iter()
                    .filter(|column| column.eq_ignore_ascii_case(name))
                    .count()
                    != 1
                {
                    return Err(Error::new(format!(
                        "unknown or ambiguous compound ORDER BY output: {name}"
                    )));
                }
            }
            for expr in compound.limit.iter().chain(&compound.offset) {
                validate_constant(expr, bindings)?;
            }
            Ok(columns)
        }
        Statement::With { ctes, body } => {
            let mut child = Context::child(context, None)?;
            reserve_names(&mut child, ctes)?;
            for cte in ctes {
                let columns = {
                    let bound = Bindings::Query {
                        bindings,
                        context: &child,
                    };
                    schema(&cte.query, &bound)?
                };
                let table = materialized(cte, columns, Vec::new())?;
                child
                    .tables
                    .insert(cte.name.to_ascii_lowercase(), Some(table));
            }
            let bound = Bindings::Query {
                bindings,
                context: &child,
            };
            schema(body, &bound)
        }
        _ => Err(Error::new("subquery and WITH bodies must be read queries")),
    }
}

pub(crate) fn validate_constant(expr: &Expr, bindings: &Bindings<'_>) -> Result<()> {
    if let Some(context) = bindings.query_context() {
        let mut child = Context::child(context, None)?;
        child.outer_barrier = true;
        let bound = Bindings::Query {
            bindings,
            context: &child,
        };
        crate::validate::expression(expr, &Scope::default(), false, &bound)
    } else {
        crate::validate::expression(expr, &Scope::default(), false, bindings)
    }
}

pub(crate) fn validate_expr(
    expr: &Expr,
    scope: &Scope,
    allow_aggregate: bool,
    bindings: &Bindings<'_>,
) -> Result<()> {
    let query = match expr {
        Expr::ScalarSubquery(query) | Expr::Exists(query) => query,
        Expr::InSubquery { expr, query, .. } => {
            crate::validate::expression(expr, scope, allow_aggregate, bindings)?;
            query
        }
        _ => return Err(Error::new("expected subquery expression")),
    };
    let context = bindings
        .query_context()
        .ok_or_else(|| Error::new("subqueries require a query context"))?;
    let child = Context::child(context, Some(scope))?;
    let bound = Bindings::Query {
        bindings,
        context: &child,
    };
    let columns = schema(query, &bound)?;
    if !matches!(expr, Expr::Exists(_)) && columns.len() != 1 {
        return Err(Error::new(
            "scalar/IN subquery must return exactly one column",
        ));
    }
    Ok(())
}

pub(crate) fn eval_subquery(
    expr: &Expr,
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Value> {
    if let Some(context) = bindings.disk_context() {
        return context.eval_subquery(expr, scope, group, bindings);
    }
    let query = match expr {
        Expr::ScalarSubquery(query) | Expr::Exists(query) | Expr::InSubquery { query, .. } => query,
        _ => return Err(Error::new("expected subquery expression")),
    };
    let context = bindings
        .query_context()
        .ok_or_else(|| Error::new("subqueries require a query context"))?;
    let child = Context::child(context, Some(scope))?;
    let bound = Bindings::Query {
        bindings,
        context: &child,
    };
    // EXISTS validates the original projection but does not evaluate its
    // values. Keep grouped cardinality and pages while avoiding irrelevant
    // projection/ordering expressions (including scalar subqueries).
    let existence;
    let query = if matches!(expr, Expr::Exists(_)) {
        existence = existence_query(query);
        &existence
    } else {
        query.as_ref()
    };
    let QueryResult::Select { columns, mut rows } = run(query, &bound)? else {
        return Err(Error::new("subquery requires a read query"));
    };
    if matches!(expr, Expr::Exists(_)) {
        return Ok(Value::Boolean(!rows.is_empty()));
    }
    if columns.len() != 1 {
        return Err(Error::new(
            "scalar/IN subquery must return exactly one column",
        ));
    }
    if let Expr::InSubquery { expr, negated, .. } = expr {
        let value = eval_expr_bound(expr, scope, group, bindings)?;
        if rows.is_empty() {
            return Ok(Value::Boolean(*negated));
        }
        let mut null = value.is_null();
        for row in rows {
            bindings.step(1)?;
            if row[0].is_null() {
                null = true;
            } else if !value.is_null() && row[0] == value {
                return Ok(Value::Boolean(!negated));
            }
        }
        Ok(if null {
            Value::Null
        } else {
            Value::Boolean(*negated)
        })
    } else {
        if rows.len() > 1 {
            return Err(Error::new("scalar subquery returned more than one row"));
        }
        Ok(rows
            .pop()
            .and_then(|mut row| row.pop())
            .unwrap_or(Value::Null))
    }
}

pub(crate) fn existence_query(query: &Statement) -> Statement {
    match query {
        Statement::Derived(query) => Statement::Derived(Box::new(existence_query(query))),
        Statement::Select(select) if !select.distinct || select.offset.is_none() => {
            let mut select = select.clone();
            let aggregate = select.projections.iter().any(|item| matches!(item, SelectItem::Expr { expr, .. } if crate::eval::contains_aggregate(expr)))
                || select.having.as_ref().is_some_and(crate::eval::contains_aggregate)
                || select.order_by.iter().any(|order| crate::eval::contains_aggregate(&order.expr));
            let expr = if aggregate {
                Expr::Function {
                    name: "count".into(),
                    args: vec![Expr::Star],
                    distinct: false,
                }
            } else {
                Expr::Literal(Value::Integer(1))
            };
            select.projections = vec![SelectItem::Expr { expr, alias: None }];
            select.distinct = false;
            select.order_by.clear();
            Statement::Select(select)
        }
        Statement::CompoundSelect(query) if query.offset.is_none() => {
            let mut query = query.clone();
            for operand in &mut query.operands {
                let Statement::Select(replacement) =
                    existence_query(&Statement::Select(Box::new(operand.clone())))
                else {
                    unreachable!()
                };
                *operand = *replacement;
            }
            query.order_by.clear();
            Statement::CompoundSelect(query)
        }
        Statement::With { ctes, body } => Statement::With {
            ctes: ctes.clone(),
            body: Box::new(existence_query(body)),
        },
        _ => query.clone(),
    }
}

/// A subquery is evaluated once per outer group. Every reference resolving to
/// that outer row therefore has to obey the outer query's GROUP BY contract.
pub(crate) fn grouped_correlations(
    query: &Statement,
    outer: &Scope,
    groups: &[Expr],
    bindings: &Bindings<'_>,
) -> Result<()> {
    fn expression(
        expr: &Expr,
        locals: &[Scope],
        outer: &Scope,
        groups: &[Expr],
        bindings: &Bindings<'_>,
    ) -> Result<()> {
        match expr {
            Expr::Column { table, name } => {
                for scope in locals.iter().rev() {
                    if local_column(scope, table.as_deref(), name)?.is_some() {
                        return Ok(());
                    }
                }
                if local_column(outer, table.as_deref(), name)?.is_some() {
                    crate::validate::grouped(expr, outer, groups, bindings)?;
                }
            }
            Expr::ScalarSubquery(query) | Expr::Exists(query) => {
                return statement(query, locals, outer, groups, bindings)
            }
            Expr::InSubquery { query, .. } => statement(query, locals, outer, groups, bindings)?,
            _ => {}
        }
        for child in crate::validate::children(expr) {
            expression(child, locals, outer, groups, bindings)?;
        }
        Ok(())
    }
    fn statement(
        query: &Statement,
        locals: &[Scope],
        outer: &Scope,
        groups: &[Expr],
        bindings: &Bindings<'_>,
    ) -> Result<()> {
        bindings.step(1)?;
        let context = bindings
            .query_context()
            .ok_or_else(|| Error::new("query context is unavailable"))?;
        match query {
            // Binding checks the derived source behind its own outer barrier.
            // Its references cannot constrain this outer query's grouping.
            Statement::Derived(_) => {}
            Statement::With { ctes, body } => {
                let mut child = Context::child(context, None)?;
                reserve_names(&mut child, ctes)?;
                for cte in ctes {
                    let columns = {
                        let bound = Bindings::Query {
                            bindings,
                            context: &child,
                        };
                        statement(&cte.query, locals, outer, groups, &bound)?;
                        schema(&cte.query, &bound)?
                    };
                    child.tables.insert(
                        cte.name.to_ascii_lowercase(),
                        Some(materialized(cte, columns, Vec::new())?),
                    );
                }
                let bound = Bindings::Query {
                    bindings,
                    context: &child,
                };
                statement(body, locals, outer, groups, &bound)?;
            }
            Statement::Select(select) => {
                let mut locals = locals.to_vec();
                let mut local = Scope::default();
                if let Some(from) = &select.from {
                    local.entries.extend(
                        crate::validate::table_scope(
                            table(context.catalog, bindings, &from.name)?,
                            from.alias.as_deref().unwrap_or(&from.name),
                        )
                        .entries,
                    );
                    for join in &from.joins {
                        local.entries.extend(
                            crate::validate::table_scope(
                                table(context.catalog, bindings, &join.table)?,
                                join.alias.as_deref().unwrap_or(&join.table),
                            )
                            .entries,
                        );
                    }
                }
                locals.push(local);
                let mut roots = Vec::new();
                crate::params::statement_roots(query, &mut roots);
                for root in roots {
                    expression(root, &locals, outer, groups, bindings)?;
                }
            }
            Statement::CompoundSelect(compound) => {
                for select in &compound.operands {
                    statement(
                        &Statement::Select(Box::new(select.clone())),
                        locals,
                        outer,
                        groups,
                        bindings,
                    )?;
                }
                for expr in compound.limit.iter().chain(&compound.offset) {
                    expression(expr, locals, outer, groups, bindings)?;
                }
            }
            _ => return Err(Error::new("subquery requires a read query")),
        }
        Ok(())
    }
    let context = bindings
        .query_context()
        .ok_or_else(|| Error::new("query context is unavailable"))?;
    let child = Context::child(context, Some(outer))?;
    let bound = Bindings::Query {
        bindings,
        context: &child,
    };
    statement(query, &[], outer, groups, &bound)
}
