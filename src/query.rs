//! Lexical read-query contexts over borrowed catalog tables and owned results.

pub mod batch;
pub mod bind;
pub mod budget;
pub mod cursor;
pub mod operator;
pub use batch::{Batch, Column, ColumnData, MAX_BATCH_ROWS};
pub use budget::{Budget, Reservation};
pub use cursor::{scan, scan_source, CatalogSource, Cursor, CursorLimits};

use crate::ast::{
    ColumnDef, CommonTableExpr, CompoundOperator, CompoundSelect, ConflictAlgorithm, Expr,
    OnConflict, OnConflictAction, SelectItem, Statement,
};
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

pub(crate) fn source_table<'a>(
    cat: &'a Catalog,
    bindings: &'a Bindings<'_>,
    name: &str,
    arguments: Option<&[Expr]>,
) -> Result<&'a Table> {
    if let Some(args) = arguments {
        crate::json::table::schema(name, args)
    } else {
        table(cat, bindings, name)
    }
}

/// Whether a statement-local CTE or disk-query definition shadows `name`.
pub(crate) fn has_local_relation(bindings: &Bindings<'_>, name: &str) -> bool {
    let key = name.to_ascii_lowercase();
    let mut context = bindings.query_context();
    while let Some(current) = context {
        if current.tables.contains_key(&key) {
            return true;
        }
        context = current.parent;
    }
    if let Some(context) = bindings.disk_context() {
        if !matches!(context.local_table(name), Ok(None)) {
            return true;
        }
    }
    false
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
        if let Some(table) = context.local_table(name)? {
            return Ok(table);
        }
    }
    cat.get_table(name)
}

pub(crate) fn table_label(name: &str, alias: &Option<String>) -> String {
    if let Some(alias) = alias {
        return alias.clone();
    }
    if let Some((schema, table)) = name.split_once('.') {
        if schema.eq_ignore_ascii_case("temp") || schema.eq_ignore_ascii_case("main") {
            return table.to_string();
        }
    }
    name.to_string()
}

fn local_column(scope: &Scope, table: Option<&str>, name: &str) -> Result<Option<Value>> {
    let mut found: Option<&Value> = None;
    for (label, column, value, _) in &scope.entries {
        if column.eq_ignore_ascii_case(name)
            && table.is_none_or(|wanted| crate::eval::table_label_matches(label, wanted))
            && (table.is_some() || !label.eq_ignore_ascii_case("excluded"))
        {
            if found.is_some() {
                return Err(Error::new(format!("ambiguous column: {name}")));
            }
            found = Some(value);
        }
    }
    if found.is_none() && table.is_none() {
        for (label, column, value, _) in &scope.entries {
            if label.eq_ignore_ascii_case("excluded") && column.eq_ignore_ascii_case(name) {
                found = Some(value);
                break;
            }
        }
    }
    if let Some(value) = found {
        return Ok(Some(value.clone()));
    }
    if table.is_some_and(|table| {
        scope
            .entries
            .iter()
            .any(|(label, _, _, _)| crate::eval::table_label_matches(label, table))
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
    let expanded = expand_views(cat, statement)?;
    let statement = &expanded;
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
    let mut statements = Vec::new();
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
    match statement {
        Statement::Derived(query)
        | Statement::InsertSelect { query, .. }
        | Statement::CreateTableAs { query, .. } => statements.push(query.as_ref()),
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            for cte in ctes {
                statements.push(&cte.query);
            }
            statements.push(body);
        }
        _ => {}
    }
    statements.into_iter().any(contains_subquery)
}

pub(crate) fn is_read(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_) | Statement::CompoundSelect(_) | Statement::Values { .. } => true,
        Statement::Pragma { name, argument } => {
            argument.is_none() || !crate::pragma::is_setter(name)
        }
        Statement::Derived(query) => is_read(query),
        Statement::Explain { .. } => true,
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            ctes.iter().all(|cte| is_read(&cte.query)) && is_read(body)
        }
        _ => false,
    }
}

fn source_mentions(from: &crate::ast::TableRef, target: &str) -> bool {
    from.arguments.is_none() && from.name.eq_ignore_ascii_case(target)
        || from
            .joins
            .iter()
            .any(|join| join.arguments.is_none() && join.table.eq_ignore_ascii_case(target))
}

/// Whether a statement refers to `name` as a source table or column qualifier.
pub(crate) fn references_table(statement: &Statement, name: &str) -> bool {
    let target = name.to_ascii_lowercase();
    let mut statements = vec![statement];
    while let Some(statement) = statements.pop() {
        match statement {
            Statement::Select(select) => {
                if select
                    .from
                    .as_ref()
                    .is_some_and(|from| source_mentions(from, &target))
                {
                    return true;
                }
            }
            Statement::CompoundSelect(compound) => {
                for operand in &compound.operands {
                    if operand
                        .from
                        .as_ref()
                        .is_some_and(|from| source_mentions(from, &target))
                    {
                        return true;
                    }
                }
            }
            _ => {}
        }
        let mut roots = Vec::new();
        crate::params::statement_roots(statement, &mut roots);
        while let Some(expr) = roots.pop() {
            if let Expr::Column {
                table: Some(table), ..
            } = expr
            {
                if table.eq_ignore_ascii_case(&target) {
                    return true;
                }
            }
            match expr {
                Expr::ScalarSubquery(query) | Expr::Exists(query) => statements.push(query),
                Expr::InSubquery { query, .. } => statements.push(query),
                _ => {}
            }
            roots.extend(crate::validate::children(expr));
        }
        match statement {
            Statement::Derived(query)
            | Statement::InsertSelect { query, .. }
            | Statement::CreateTableAs { query, .. } => statements.push(query),
            Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
                for cte in ctes {
                    statements.push(&cte.query);
                }
                statements.push(body);
            }
            _ => {}
        }
    }
    false
}

/// Materialize a WITH's read definitions, then invoke the mutation callback
/// while the borrowed statement-start catalog and lexical tables stay alive.
pub(crate) fn with_definitions<T>(
    cat: &Catalog,
    ctes: &[CommonTableExpr],
    recursive: bool,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    action: impl FnOnce(&Bindings<'_>) -> Result<T>,
) -> Result<T> {
    with_catalog(cat, bindings, limits, |bound| {
        let parent = bound.query_context().unwrap();
        let mut child = Context::child(parent, None)?;
        reserve_names(&mut child, ctes)?;
        schema_ctes(&mut child, ctes, recursive, bound)?;
        reserve_materialization(&mut child, ctes, recursive, bound)?;
        let nested = Bindings::Query {
            bindings: bound,
            context: &child,
        };
        action(&nested)
    })
}

fn schema_ctes(
    child: &mut Context<'_>,
    ctes: &[CommonTableExpr],
    recursive: bool,
    bindings: &Bindings<'_>,
) -> Result<()> {
    for cte in ctes {
        if recursive && references_table(&cte.query, &cte.name) {
            let columns = recursive_base_columns(child, cte, bindings)?;
            child.tables.insert(
                cte.name.to_ascii_lowercase(),
                Some(materialized(cte, columns, Vec::new())?),
            );
            let bound = Bindings::Query {
                bindings,
                context: child,
            };
            schema(&cte.query, &bound)?;
        } else {
            let columns = {
                let nested = Bindings::Query {
                    bindings,
                    context: child,
                };
                schema(&cte.query, &nested)?
            };
            child.tables.insert(
                cte.name.to_ascii_lowercase(),
                Some(materialized(cte, columns, Vec::new())?),
            );
        }
    }
    Ok(())
}

pub(crate) fn validate_recursive_query(query: &CompoundSelect) -> Result<()> {
    if query.operands.len() < 2 {
        return Err(Error::new(
            "recursive CTE requires a base arm and a recursive arm",
        ));
    }
    if query
        .operators
        .iter()
        .any(|op| !matches!(op, CompoundOperator::Union | CompoundOperator::UnionAll))
    {
        return Err(Error::new(
            "recursive CTE supports only UNION and UNION ALL",
        ));
    }
    if !query.order_by.is_empty() || query.limit.is_some() || query.offset.is_some() {
        return Err(Error::new(
            "recursive CTE cannot have ORDER BY, LIMIT or OFFSET",
        ));
    }
    for operand in &query.operands {
        if !operand.order_by.is_empty() || operand.limit.is_some() || operand.offset.is_some() {
            return Err(Error::new(
                "compound SELECT operands cannot have local tails",
            ));
        }
    }
    for operand in &query.operands[1..] {
        let aggregate = operand.projections.iter().any(|item| {
            matches!(item, SelectItem::Expr { expr, .. } if crate::eval::contains_aggregate(expr))
        }) || operand
            .having
            .as_ref()
            .is_some_and(crate::eval::contains_aggregate)
            || operand
                .order_by
                .iter()
                .any(|order| crate::eval::contains_aggregate(&order.expr));
        if aggregate || !operand.group_by.is_empty() {
            return Err(Error::new(
                "recursive CTE arm cannot use aggregates or GROUP BY",
            ));
        }
    }
    Ok(())
}

/// Column names of the base arm while the recursive name is still hidden.
fn recursive_base_columns(
    child: &Context<'_>,
    cte: &CommonTableExpr,
    bindings: &Bindings<'_>,
) -> Result<Vec<String>> {
    let Statement::CompoundSelect(query) = cte.query.as_ref() else {
        return Err(Error::new(
            "recursive CTE requires a UNION/UNION ALL of a base and recursive arm",
        ));
    };
    validate_recursive_query(query)?;
    let bound = Bindings::Query {
        bindings,
        context: child,
    };
    Ok(exec::plan_select(child.catalog, &query.operands[0], &bound)?.names)
}

fn charge_cte(
    bindings: &Bindings<'_>,
    count: &mut usize,
    bytes: &mut usize,
    row: &Row,
    limits: QueryLimits,
) -> Result<()> {
    bindings.step(1)?;
    *count = count.saturating_add(1);
    *bytes = row.iter().fold(*bytes, |total, value| {
        total.saturating_add(value.payload_bytes())
    });
    if *count > limits.max_intermediate_rows || *bytes > limits.max_intermediate_bytes {
        return Err(Error::new("CTE materialization limit exceeded"));
    }
    Ok(())
}

fn materialize_recursive(
    child: &mut Context<'_>,
    cte: &CommonTableExpr,
    bindings: &Bindings<'_>,
    count: &mut usize,
    bytes: &mut usize,
) -> Result<()> {
    let Statement::CompoundSelect(query) = cte.query.as_ref() else {
        unreachable!("recursive query validated above")
    };
    // Base arm runs with the recursive name hidden.
    let (columns, mut all) = {
        let bound = Bindings::Query {
            bindings,
            context: &*child,
        };
        let QueryResult::Select { columns, rows } = run(
            &Statement::Select(Box::new(query.operands[0].clone())),
            &bound,
        )?
        else {
            return Err(Error::new("recursive CTE requires a read query"));
        };
        (columns, rows)
    };
    let distinct = query.operators.contains(&CompoundOperator::Union);
    let mut seen: HashSet<Row> = HashSet::new();
    if distinct {
        for row in &all {
            seen.insert(row.clone());
        }
    }
    for row in &all {
        charge_cte(bindings, count, bytes, row, child.limits)?;
    }
    let mut working = all.clone();
    let mut rounds = 0usize;
    while !working.is_empty() {
        rounds += 1;
        if rounds > 1000 {
            return Err(Error::new("recursive CTE exceeded iteration limit of 1000"));
        }
        child.tables.insert(
            cte.name.to_ascii_lowercase(),
            Some(materialized(cte, columns.clone(), working.clone())?),
        );
        let mut next: Vec<Row> = Vec::new();
        for (index, operand) in query.operands.iter().enumerate().skip(1) {
            let rows = {
                let bound = Bindings::Query {
                    bindings,
                    context: &*child,
                };
                let QueryResult::Select { rows, .. } =
                    run(&Statement::Select(Box::new(operand.clone())), &bound)?
                else {
                    return Err(Error::new("recursive CTE requires a read query"));
                };
                rows
            };
            let operator = query.operators[index - 1];
            for row in rows {
                bindings.step(1)?;
                if operator == CompoundOperator::Union {
                    if !seen.insert(row.clone()) {
                        continue;
                    }
                } else if distinct {
                    seen.insert(row.clone());
                }
                next.push(row);
            }
        }
        for row in &next {
            charge_cte(bindings, count, bytes, row, child.limits)?;
        }
        all.extend(next.iter().cloned());
        working = next;
    }
    child.tables.insert(
        cte.name.to_ascii_lowercase(),
        Some(materialized(cte, columns, all)?),
    );
    Ok(())
}

fn reserve_materialization(
    child: &mut Context<'_>,
    ctes: &[CommonTableExpr],
    recursive: bool,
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
        if recursive && references_table(&cte.query, &cte.name) {
            materialize_recursive(child, cte, bindings, &mut count, &mut bytes)?;
            continue;
        }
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
            charge_cte(bindings, &mut count, &mut bytes, row, child.limits)?;
        }
        child.tables.insert(
            cte.name.to_ascii_lowercase(),
            Some(materialized(cte, columns, rows)?),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_statement(
    cat: &Catalog,
    table: &str,
    columns: &[String],
    query: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    or_conflict: Option<ConflictAlgorithm>,
    on_conflict: Option<&OnConflict>,
    returning: &[SelectItem],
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
    let rows = insert_source_rows(cat, query, bindings, limits, width)?;
    Ok(Statement::Insert {
        table: table.into(),
        columns: columns.to_vec(),
        rows: rows
            .into_iter()
            .map(|row| row.into_iter().map(Expr::Literal).collect())
            .collect(),
        or_conflict,
        on_conflict: on_conflict.cloned(),
        returning: returning.to_vec(),
    })
}

/// Execute the source query of INSERT ... SELECT with the target width check.
pub(crate) fn insert_source_rows(
    cat: &Catalog,
    query: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    width: usize,
) -> Result<Vec<Row>> {
    with_catalog(cat, bindings, limits, |bound| {
        let output = schema(query, bound)?;
        if width != output.len() {
            return Err(Error::new(
                "INSERT query width does not match target columns",
            ));
        }
        let selected = match bound.disk_context() {
            Some(context) => context.select_into_temp(query, bound)?,
            None => run(query, bound)?,
        };
        let QueryResult::Select { rows, .. } = selected else {
            return Err(Error::new("INSERT source requires a read query"));
        };
        Ok(rows)
    })
}

/// Materialize all rows of a view for INSTEAD OF UPDATE and DELETE statements.
pub(crate) fn view_rows(
    cat: &Catalog,
    view_name: &str,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
) -> Result<Vec<Row>> {
    let select = Statement::Select(Box::new(crate::ast::Select {
        distinct: false,
        projections: vec![SelectItem::Star],
        from: Some(crate::ast::TableRef {
            name: view_name.to_string(),
            arguments: None,
            alias: None,
            joins: Vec::new(),
        }),
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
    }));
    let expanded = expand_views(cat, &select)?;
    with_catalog(cat, bindings, limits, |bound| {
        schema(&expanded, bound)?;
        let QueryResult::Select { rows, .. } = run(&expanded, bound)? else {
            return Err(Error::new("view requires a read query"));
        };
        Ok(rows)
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
        Statement::Values {
            rows,
            order_by,
            limit,
            offset,
        } => exec::values_rows(rows, order_by, limit, offset, bindings),
        Statement::Pragma { name, argument } => {
            if matches!(name.as_str(), "integrity_check" | "quick_check") {
                for table in context.catalog.tables.values() {
                    table.validate_schema()?;
                    for row in &table.rows {
                        bindings.step(1)?;
                        table.validate_row(row)?;
                    }
                    if name == "integrity_check" {
                        let mut rebuilt = table.clone();
                        rebuilt.rebuild_indexes()?;
                        for (key, index) in &table.indexes {
                            if rebuilt.indexes[key].map != index.map {
                                return Err(Error::new(format!("inconsistent index '{key}'")));
                            }
                        }
                    }
                }
                if name == "integrity_check" {
                    crate::constraints::validate_local_bound(context.catalog, bindings)?;
                }
            }
            if name == "foreign_key_check" {
                let columns = crate::pragma::schema(name, argument.as_ref())?;
                let mut rows = Vec::new();
                crate::constraints::foreign::check(
                    context.catalog,
                    argument.as_ref(),
                    None,
                    bindings,
                    |row| {
                        rows.push(row);
                        Ok(())
                    },
                )?;
                return Ok(QueryResult::Select { columns, rows });
            }
            let (columns, rows) = crate::pragma::rows(
                context.catalog,
                name,
                argument.as_ref(),
                bindings.pragma_settings(),
            )?;
            Ok(QueryResult::Select { columns, rows })
        }
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            let recursive = matches!(statement, Statement::WithRecursive { .. });
            let mut child = Context::child(context, None)?;
            reserve_names(&mut child, ctes)?;
            reserve_materialization(&mut child, ctes, recursive, bindings)?;
            let bound = Bindings::Query {
                bindings,
                context: &child,
            };
            run(body, &bound)
        }
        Statement::Explain {
            query_plan,
            statement,
        } => {
            let mut actual = None;
            if *query_plan
                && !matches!(statement.as_ref(), Statement::Explain { .. })
                && is_read(statement)
            {
                let control = crate::execution::ExecutionControl::new(
                    bindings.execution_limits(),
                    bindings.cancellation_token(),
                );
                control.set_pragmas(bindings.pragma_settings());
                let trace_bindings = Bindings::Controlled {
                    bindings,
                    control: &control,
                };
                if schema(statement, &trace_bindings).is_ok() {
                    if let Ok(QueryResult::Select { rows, .. }) = run(statement, &trace_bindings) {
                        actual = Some(crate::explain::ExplainActual {
                            total_rows: rows.len() as u64,
                            plan_rows: BTreeMap::new(),
                        });
                    }
                }
            }
            crate::explain::explain(
                context.catalog,
                statement,
                *query_plan,
                bindings,
                false,
                actual.as_ref(),
            )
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
            autoincrement: false,
            collation: None,
            hidden: false,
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
        Statement::Values { rows, .. } => exec::values_schema(rows, bindings),
        Statement::Pragma { name, argument } => crate::pragma::schema(name, argument.as_ref()),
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
                match &order.expr {
                    Expr::Literal(Value::Integer(k)) => {
                        if *k < 1 || *k as usize > columns.len() {
                            return Err(Error::new(format!(
                                "compound ORDER BY term out of range - should be between 1 and {}",
                                columns.len()
                            )));
                        }
                    }
                    Expr::Column { table: None, name } => {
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
                    _ => return Err(Error::new(
                        "compound ORDER BY requires an unqualified output name, alias or ordinal",
                    )),
                }
            }
            for expr in compound.limit.iter().chain(&compound.offset) {
                validate_constant(expr, bindings)?;
            }
            Ok(columns)
        }
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            let recursive = matches!(statement, Statement::WithRecursive { .. });
            let mut child = Context::child(context, None)?;
            reserve_names(&mut child, ctes)?;
            schema_ctes(&mut child, ctes, recursive, bindings)?;
            let bound = Bindings::Query {
                bindings,
                context: &child,
            };
            schema(body, &bound)
        }
        Statement::Explain { query_plan, .. } => Ok(crate::explain::columns(*query_plan)),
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

struct ViewState {
    next: usize,
}

/// Replace FROM/JOIN references to views with materialized derived CTEs.
/// Every expanded view becomes a nonlateral derived source appended to the
/// enclosing statement's WITH clause.
pub(crate) fn expand_views(cat: &Catalog, statement: &Statement) -> Result<Statement> {
    if cat.views.is_empty() {
        return Ok(statement.clone());
    }
    let mut state = ViewState { next: 0 };
    let mut stack = Vec::new();
    expand_statement(cat, statement, &mut state, &mut stack)
}

fn wrap_with(ctes: Vec<CommonTableExpr>, body: Statement) -> Statement {
    if ctes.is_empty() {
        body
    } else {
        Statement::With {
            ctes,
            body: Box::new(body),
        }
    }
}

fn expand_statement(
    cat: &Catalog,
    statement: &Statement,
    state: &mut ViewState,
    stack: &mut Vec<String>,
) -> Result<Statement> {
    Ok(match statement {
        Statement::Select(select) => {
            let mut ctes = Vec::new();
            let mut select = (**select).clone();
            expand_select(cat, &mut select, state, stack, &mut ctes)?;
            wrap_with(ctes, Statement::Select(Box::new(select)))
        }
        Statement::CompoundSelect(compound) => {
            let mut ctes = Vec::new();
            let mut compound = (**compound).clone();
            for operand in &mut compound.operands {
                expand_select(cat, operand, state, stack, &mut ctes)?;
            }
            for order in &mut compound.order_by {
                order.expr = expand_expr(cat, &order.expr, state, stack)?;
            }
            compound.limit = compound
                .limit
                .as_ref()
                .map(|e| expand_expr(cat, e, state, stack))
                .transpose()?;
            compound.offset = compound
                .offset
                .as_ref()
                .map(|e| expand_expr(cat, e, state, stack))
                .transpose()?;
            wrap_with(ctes, Statement::CompoundSelect(Box::new(compound)))
        }
        Statement::Values {
            rows,
            order_by,
            limit,
            offset,
        } => {
            let rows = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|expr| expand_expr(cat, expr, state, stack))
                        .collect::<Result<Vec<_>>>()
                })
                .collect::<Result<Vec<_>>>()?;
            let order_by = order_by
                .iter()
                .map(|order| {
                    Ok(crate::ast::OrderBy {
                        expr: expand_expr(cat, &order.expr, state, stack)?,
                        desc: order.desc,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let limit = limit
                .as_ref()
                .map(|e| expand_expr(cat, e, state, stack))
                .transpose()?;
            let offset = offset
                .as_ref()
                .map(|e| expand_expr(cat, e, state, stack))
                .transpose()?;
            Statement::Values {
                rows,
                order_by,
                limit,
                offset,
            }
        }
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            let recursive = matches!(statement, Statement::WithRecursive { .. });
            let ctes = ctes
                .iter()
                .map(|cte| {
                    Ok(CommonTableExpr {
                        name: cte.name.clone(),
                        columns: cte.columns.clone(),
                        query: Box::new(expand_statement(cat, &cte.query, state, stack)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let body = Box::new(expand_statement(cat, body, state, stack)?);
            if recursive {
                Statement::WithRecursive { ctes, body }
            } else {
                Statement::With { ctes, body }
            }
        }
        Statement::Derived(query) => {
            Statement::Derived(Box::new(expand_statement(cat, query, state, stack)?))
        }
        Statement::Explain {
            query_plan,
            statement,
        } => Statement::Explain {
            query_plan: *query_plan,
            statement: Box::new(expand_statement(cat, statement, state, stack)?),
        },
        Statement::Analyze { table } => Statement::Analyze {
            table: table.clone(),
        },
        Statement::InsertSelect {
            table,
            columns,
            query,
            or_conflict,
            on_conflict,
            returning,
        } => Statement::InsertSelect {
            table: table.clone(),
            columns: columns.clone(),
            query: Box::new(expand_statement(cat, query, state, stack)?),
            or_conflict: *or_conflict,
            on_conflict: expand_on_conflict(cat, on_conflict, state, stack)?,
            returning: expand_returning(cat, returning, state, stack)?,
        },
        Statement::Insert {
            table,
            columns,
            rows,
            or_conflict,
            on_conflict,
            returning,
        } => Statement::Insert {
            table: table.clone(),
            columns: columns.clone(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|expr| expand_expr(cat, expr, state, stack))
                        .collect::<Result<Vec<_>>>()
                })
                .collect::<Result<Vec<_>>>()?,
            or_conflict: *or_conflict,
            on_conflict: expand_on_conflict(cat, on_conflict, state, stack)?,
            returning: expand_returning(cat, returning, state, stack)?,
        },
        Statement::Update {
            table,
            alias,
            assignments,
            from,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        } => {
            let mut ctes = Vec::new();
            let mut from = from.clone();
            if let Some(tr) = &mut from {
                expand_from(cat, tr, state, stack, &mut ctes)?;
            }
            let update = Statement::Update {
                table: table.clone(),
                alias: alias.clone(),
                assignments: assignments
                    .iter()
                    .map(|(column, expr)| {
                        Ok((column.clone(), expand_expr(cat, expr, state, stack)?))
                    })
                    .collect::<Result<Vec<_>>>()?,
                from,
                where_clause: where_clause
                    .as_ref()
                    .map(|e| expand_expr(cat, e, state, stack))
                    .transpose()?,
                order_by: order_by
                    .iter()
                    .map(|order| {
                        Ok(crate::ast::OrderBy {
                            expr: expand_expr(cat, &order.expr, state, stack)?,
                            desc: order.desc,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
                limit: limit
                    .as_ref()
                    .map(|e| expand_expr(cat, e, state, stack))
                    .transpose()?,
                offset: offset
                    .as_ref()
                    .map(|e| expand_expr(cat, e, state, stack))
                    .transpose()?,
                returning: expand_returning(cat, returning, state, stack)?,
            };
            wrap_with(ctes, update)
        }
        Statement::CreateTableAs {
            name,
            if_not_exists,
            temporary,
            query,
        } => Statement::CreateTableAs {
            name: name.clone(),
            if_not_exists: *if_not_exists,
            temporary: *temporary,
            query: Box::new(expand_statement(cat, query, state, stack)?),
        },
        Statement::Delete {
            table,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        } => Statement::Delete {
            table: table.clone(),
            where_clause: where_clause
                .as_ref()
                .map(|e| expand_expr(cat, e, state, stack))
                .transpose()?,
            order_by: order_by
                .iter()
                .map(|order| {
                    Ok(crate::ast::OrderBy {
                        expr: expand_expr(cat, &order.expr, state, stack)?,
                        desc: order.desc,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            limit: limit
                .as_ref()
                .map(|e| expand_expr(cat, e, state, stack))
                .transpose()?,
            offset: offset
                .as_ref()
                .map(|e| expand_expr(cat, e, state, stack))
                .transpose()?,
            returning: expand_returning(cat, returning, state, stack)?,
        },
        other => other.clone(),
    })
}

fn expand_select(
    cat: &Catalog,
    select: &mut crate::ast::Select,
    state: &mut ViewState,
    stack: &mut Vec<String>,
    ctes: &mut Vec<CommonTableExpr>,
) -> Result<()> {
    if let Some(from) = &mut select.from {
        expand_from(cat, from, state, stack, ctes)?;
    }
    for item in &mut select.projections {
        if let SelectItem::Expr { expr, .. } = item {
            *expr = expand_expr(cat, expr, state, stack)?;
        }
    }
    if let Some(where_clause) = &mut select.where_clause {
        *where_clause = expand_expr(cat, where_clause, state, stack)?;
    }
    for group in &mut select.group_by {
        *group = expand_expr(cat, group, state, stack)?;
    }
    if let Some(having) = &mut select.having {
        *having = expand_expr(cat, having, state, stack)?;
    }
    for order in &mut select.order_by {
        order.expr = expand_expr(cat, &order.expr, state, stack)?;
    }
    select.limit = select
        .limit
        .as_ref()
        .map(|e| expand_expr(cat, e, state, stack))
        .transpose()?;
    select.offset = select
        .offset
        .as_ref()
        .map(|e| expand_expr(cat, e, state, stack))
        .transpose()?;
    Ok(())
}

fn expand_from(
    cat: &Catalog,
    from: &mut crate::ast::TableRef,
    state: &mut ViewState,
    stack: &mut Vec<String>,
    ctes: &mut Vec<CommonTableExpr>,
) -> Result<()> {
    expand_source(
        cat,
        &mut from.name,
        &mut from.alias,
        &mut from.arguments,
        state,
        stack,
        ctes,
    )?;
    for join in &mut from.joins {
        expand_source(
            cat,
            &mut join.table,
            &mut join.alias,
            &mut join.arguments,
            state,
            stack,
            ctes,
        )?;
        if let Some(on) = &mut join.on {
            *on = expand_expr(cat, on, state, stack)?;
        }
    }
    Ok(())
}

fn expand_source(
    cat: &Catalog,
    name: &mut String,
    alias: &mut Option<String>,
    arguments: &mut Option<Vec<Expr>>,
    state: &mut ViewState,
    stack: &mut Vec<String>,
    ctes: &mut Vec<CommonTableExpr>,
) -> Result<()> {
    if let Some(args) = arguments {
        for expr in args {
            *expr = expand_expr(cat, expr, state, stack)?;
        }
        return Ok(());
    }
    let qualified_main = Catalog::main_qualified(name).map(str::to_string);
    let key = qualified_main
        .as_deref()
        .unwrap_or(name)
        .to_ascii_lowercase();
    if qualified_main.is_none()
        && Catalog::temp_qualified(name).is_none()
        && cat.temp.tables.contains_key(&key)
    {
        return Ok(());
    }
    if Catalog::temp_qualified(name).is_some() {
        return Ok(());
    }
    let Some(view) = cat.views.get(&key) else {
        return Ok(());
    };
    if stack.iter().any(|active| active == &key) {
        return Err(Error::new(format!("view cycle: {}", view.name)));
    }
    let view_name = view.name.clone();
    let view_columns = view.columns.clone();
    let view_query = view.query.clone();
    stack.push(key);
    let expanded = expand_statement(cat, &view_query, state, stack);
    stack.pop();
    let expanded = expanded?;
    let cte_name = loop {
        state.next += 1;
        let candidate = format!("__rusql_view_{}", state.next);
        if !cat.tables.contains_key(&candidate)
            && !cat.views.contains_key(&candidate)
            && !ctes.iter().any(|cte| cte.name == candidate)
        {
            break candidate;
        }
    };
    ctes.push(CommonTableExpr {
        name: cte_name.clone(),
        columns: view_columns,
        query: Box::new(Statement::Derived(Box::new(expanded))),
    });
    if alias.is_none() {
        *alias = Some(view_name);
    }
    *name = cte_name;
    Ok(())
}

fn expand_returning(
    cat: &Catalog,
    returning: &[SelectItem],
    state: &mut ViewState,
    stack: &mut Vec<String>,
) -> Result<Vec<SelectItem>> {
    returning
        .iter()
        .map(|item| match item {
            SelectItem::Star => Ok(SelectItem::Star),
            SelectItem::QualifiedStar(table) => Ok(SelectItem::QualifiedStar(table.clone())),
            SelectItem::Expr { expr, alias } => Ok(SelectItem::Expr {
                expr: expand_expr(cat, expr, state, stack)?,
                alias: alias.clone(),
            }),
        })
        .collect()
}

fn expand_on_conflict(
    cat: &Catalog,
    on_conflict: &Option<OnConflict>,
    state: &mut ViewState,
    stack: &mut Vec<String>,
) -> Result<Option<OnConflict>> {
    let Some(on_conflict) = on_conflict else {
        return Ok(None);
    };
    let action = match &on_conflict.action {
        OnConflictAction::Nothing => OnConflictAction::Nothing,
        OnConflictAction::Update {
            assignments,
            where_clause,
        } => OnConflictAction::Update {
            assignments: assignments
                .iter()
                .map(|(column, expr)| Ok((column.clone(), expand_expr(cat, expr, state, stack)?)))
                .collect::<Result<Vec<_>>>()?,
            where_clause: where_clause
                .as_ref()
                .map(|expr| expand_expr(cat, expr, state, stack))
                .transpose()?,
        },
    };
    Ok(Some(OnConflict {
        target: on_conflict.target.clone(),
        action,
    }))
}

fn expand_expr(
    cat: &Catalog,
    expr: &Expr,
    state: &mut ViewState,
    stack: &mut Vec<String>,
) -> Result<Expr> {
    let recurse = |e: &Expr, state: &mut ViewState, stack: &mut Vec<String>| {
        expand_expr(cat, e, state, stack)
    };
    Ok(match expr {
        Expr::ScalarSubquery(query) => {
            Expr::ScalarSubquery(Box::new(expand_statement(cat, query, state, stack)?))
        }
        Expr::Exists(query) => Expr::Exists(Box::new(expand_statement(cat, query, state, stack)?)),
        Expr::InSubquery {
            expr: inner,
            query,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(recurse(inner, state, stack)?),
            query: Box::new(expand_statement(cat, query, state, stack)?),
            negated: *negated,
        },
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(recurse(inner, state, stack)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(recurse(left, state, stack)?),
            op: *op,
            right: Box::new(recurse(right, state, stack)?),
        },
        Expr::IsNull {
            expr: inner,
            negated,
        } => Expr::IsNull {
            expr: Box::new(recurse(inner, state, stack)?),
            negated: *negated,
        },
        Expr::Cast { expr: inner, to } => Expr::Cast {
            expr: Box::new(recurse(inner, state, stack)?),
            to: *to,
        },
        Expr::Collate {
            expr: inner,
            collation,
        } => Expr::Collate {
            expr: Box::new(recurse(inner, state, stack)?),
            collation: *collation,
        },
        Expr::Between {
            expr: inner,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(recurse(inner, state, stack)?),
            low: Box::new(recurse(low, state, stack)?),
            high: Box::new(recurse(high, state, stack)?),
            negated: *negated,
        },
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(recurse(inner, state, stack)?),
            list: list
                .iter()
                .map(|item| recurse(item, state, stack))
                .collect::<Result<Vec<_>>>()?,
            negated: *negated,
        },
        Expr::Like {
            expr: inner,
            pattern,
            negated,
        } => Expr::Like {
            expr: Box::new(recurse(inner, state, stack)?),
            pattern: Box::new(recurse(pattern, state, stack)?),
            negated: *negated,
        },
        Expr::Glob {
            expr: inner,
            pattern,
            negated,
        } => Expr::Glob {
            expr: Box::new(recurse(inner, state, stack)?),
            pattern: Box::new(recurse(pattern, state, stack)?),
            negated: *negated,
        },
        Expr::Is {
            left,
            right,
            negated,
        } => Expr::Is {
            left: Box::new(recurse(left, state, stack)?),
            right: Box::new(recurse(right, state, stack)?),
            negated: *negated,
        },
        Expr::Function {
            name,
            args,
            distinct,
            filter,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| recurse(arg, state, stack))
                .collect::<Result<Vec<_>>>()?,
            distinct: *distinct,
            filter: filter
                .as_ref()
                .map(|filter| recurse(filter, state, stack).map(Box::new))
                .transpose()?,
        },
        Expr::Window(window) => {
            let mut window = (**window).clone();
            window.args = window
                .args
                .iter()
                .map(|arg| recurse(arg, state, stack))
                .collect::<Result<Vec<_>>>()?;
            window.filter = window
                .filter
                .as_ref()
                .map(|filter| recurse(filter, state, stack).map(Box::new))
                .transpose()?;
            window.partition_by = window
                .partition_by
                .iter()
                .map(|arg| recurse(arg, state, stack))
                .collect::<Result<Vec<_>>>()?;
            for order in &mut window.order_by {
                order.expr = recurse(&order.expr, state, stack)?;
            }
            Expr::Window(Box::new(window))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|e| recurse(e, state, stack).map(Box::new))
                .transpose()?,
            branches: branches
                .iter()
                .map(|(when, then)| {
                    Ok((recurse(when, state, stack)?, recurse(then, state, stack)?))
                })
                .collect::<Result<Vec<_>>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|e| recurse(e, state, stack).map(Box::new))
                .transpose()?,
        },
        other => other.clone(),
    })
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
                    filter: None,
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
        Statement::WithRecursive { ctes, body } => Statement::WithRecursive {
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
            // Recursive self-references only constrain the CTE's own grouping.
            Statement::WithRecursive { ctes, body } => {
                let mut child = Context::child(context, None)?;
                reserve_names(&mut child, ctes)?;
                schema_ctes(&mut child, ctes, true, bindings)?;
                for cte in ctes {
                    let bound = Bindings::Query {
                        bindings,
                        context: &child,
                    };
                    statement(&cte.query, locals, outer, groups, &bound)?;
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
                            source_table(
                                context.catalog,
                                bindings,
                                &from.name,
                                from.arguments.as_deref(),
                            )?,
                            &table_label(&from.name, &from.alias),
                        )
                        .entries,
                    );
                    for join in &from.joins {
                        local.entries.extend(
                            crate::validate::table_scope(
                                source_table(
                                    context.catalog,
                                    bindings,
                                    &join.table,
                                    join.arguments.as_deref(),
                                )?,
                                &table_label(&join.table, &join.alias),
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
            Statement::Values { .. } => {}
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
