//! Bind expressions before scanning so empty tables cannot hide invalid SQL.
use crate::ast::{Expr, Select, TableRef};
use crate::catalog::{Catalog, Table};
use crate::error::{Error, Result};
use crate::eval::{is_aggregate_call, validate_function, Scope};
use crate::params::Bindings;
use crate::value::Value;
use std::rc::Rc;

pub(crate) fn table_scope(table: &Table, label: &str) -> Scope {
    let label: Rc<str> = Rc::from(label);
    Scope {
        entries: table
            .columns
            .iter()
            .map(|c| {
                (
                    label.clone(),
                    Rc::from(c.name.as_str()),
                    Value::Null,
                    c.collation.unwrap_or_default(),
                )
            })
            .collect(),
    }
}

pub(crate) fn children(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => {
            vec![expr]
        }
        Expr::Binary { left, right, .. } => vec![left, right],
        Expr::Function { args, filter, .. } => args.iter().chain(filter.as_deref()).collect(),
        Expr::Window(window) => window
            .args
            .iter()
            .chain(window.filter.as_deref())
            .chain(window.partition_by.iter())
            .chain(window.order_by.iter().map(|order| &order.expr))
            .collect(),
        Expr::Between {
            expr, low, high, ..
        } => vec![expr, low, high],
        Expr::InList { expr, list, .. } => {
            std::iter::once(expr.as_ref()).chain(list.iter()).collect()
        }
        Expr::InSubquery { expr, .. } => vec![expr],
        Expr::Like { expr, pattern, .. } | Expr::Glob { expr, pattern, .. } => {
            vec![expr, pattern]
        }
        Expr::Is { left, right, .. } => vec![left, right],
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => operand
            .iter()
            .map(Box::as_ref)
            .chain(branches.iter().flat_map(|(a, b)| [a, b]))
            .chain(else_expr.iter().map(Box::as_ref))
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn expression(
    expr: &Expr,
    scope: &Scope,
    allow_aggregate: bool,
    bindings: &Bindings<'_>,
) -> Result<()> {
    expression_with_window(expr, scope, allow_aggregate, false, bindings)
}

/// Bind an expression that may contain window functions in its SELECT list.
pub(crate) fn expression_with_window(
    expr: &Expr,
    scope: &Scope,
    allow_aggregate: bool,
    allow_window: bool,
    bindings: &Bindings<'_>,
) -> Result<()> {
    if let Expr::Window(window) = expr {
        if !allow_window {
            return Err(Error::new("window functions are not allowed here"));
        }
        let star = window.args.iter().any(|a| matches!(a, Expr::Star));
        crate::eval::validate_window_function(
            &window.name,
            window.args.len(),
            window.distinct,
            star,
        )?;
        if window.filter.is_some() && !is_aggregate_call(&window.name, window.args.len()) {
            return Err(Error::new(
                "FILTER clause may only be used with aggregate window functions",
            ));
        }
        if !star {
            for arg in &window.args {
                expression_with_window(arg, scope, false, false, bindings)?;
            }
        }
        if let Some(filter) = &window.filter {
            expression_with_window(filter, scope, false, false, bindings)?;
        }
        for partition in &window.partition_by {
            expression_with_window(partition, scope, false, false, bindings)?;
        }
        for order in &window.order_by {
            expression_with_window(&order.expr, scope, false, false, bindings)?;
        }
        crate::eval::validate_window_frame(window)?;
        return Ok(());
    }
    match expr {
        Expr::Parameter(p) => {
            bindings.get(p.slot)?;
        }
        Expr::Column { table, name } => {
            crate::query::column(scope, table.as_deref(), name, bindings)?;
        }
        Expr::ScalarSubquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } => {
            crate::query::validate_expr(expr, scope, allow_aggregate, bindings)?;
            return Ok(());
        }
        Expr::Star => {
            return Err(Error::new(
                "'*' is only allowed in a projection or COUNT(*)",
            ))
        }
        Expr::Function {
            name,
            args,
            distinct,
            filter,
        } => {
            let aggregate = is_aggregate_call(name, args.len());
            if aggregate && !allow_aggregate {
                return Err(Error::new(format!(
                    "aggregate function {name}() is not allowed here"
                )));
            }
            let star = args.iter().any(|e| matches!(e, Expr::Star));
            validate_function(name, args.len(), *distinct, star, filter.is_some())?;
            if let Some(filter) = filter {
                expression_with_window(filter, scope, false, false, bindings)?;
            }
            if star {
                return Ok(());
            }
            for arg in args {
                expression_with_window(
                    arg,
                    scope,
                    allow_aggregate && !aggregate,
                    allow_window && !aggregate,
                    bindings,
                )?;
            }
            return Ok(());
        }
        _ => {}
    }
    for child in children(expr) {
        expression_with_window(child, scope, allow_aggregate, allow_window, bindings)?;
    }
    Ok(())
}

/// Effective condition of a join: explicit ON, or the equality conjunction
/// derived from NATURAL / USING column names.
pub(crate) fn join_condition(
    join: &crate::ast::Join,
    left: &Scope,
    right: &Table,
    right_label: &str,
) -> Result<Option<Expr>> {
    fn equality(
        left_label: &str,
        left_column: &str,
        right_label: &str,
        right_column: &str,
    ) -> Expr {
        Expr::Binary {
            left: Box::new(Expr::Column {
                table: Some(left_label.to_string()),
                name: left_column.to_string(),
            }),
            op: crate::ast::BinaryOp::Eq,
            right: Box::new(Expr::Column {
                table: Some(right_label.to_string()),
                name: right_column.to_string(),
            }),
        }
    }
    fn conjunction(terms: Vec<Expr>) -> Option<Expr> {
        let mut iter = terms.into_iter();
        let mut acc = iter.next()?;
        for term in iter {
            acc = Expr::Binary {
                left: Box::new(acc),
                op: crate::ast::BinaryOp::And,
                right: Box::new(term),
            };
        }
        Some(acc)
    }
    let left_column = |name: &str| -> Result<(String, String)> {
        let mut matches = left
            .entries
            .iter()
            .filter(|(_, column, _, _)| column.eq_ignore_ascii_case(name));
        let first = matches.next();
        if matches.next().is_some() {
            return Err(Error::new(format!("ambiguous column: {name}")));
        }
        first
            .map(|(label, column, _, _)| (label.to_string(), column.to_string()))
            .ok_or_else(|| {
                Error::new(format!(
                    "cannot join using column {name} - column not present in both tables"
                ))
            })
    };
    if join.natural {
        let mut terms = Vec::new();
        for column in &right.columns {
            if let Ok((label, left_name)) = left_column(&column.name) {
                terms.push(equality(&label, &left_name, right_label, &column.name));
            }
        }
        return Ok(conjunction(terms));
    }
    if !join.using.is_empty() {
        let mut terms = Vec::new();
        for name in &join.using {
            let (label, left_name) = left_column(name)?;
            if !right
                .columns
                .iter()
                .any(|column| column.name.eq_ignore_ascii_case(name))
            {
                return Err(Error::new(format!(
                    "cannot join using column {name} - column not present in both tables"
                )));
            }
            terms.push(equality(&label, &left_name, right_label, name));
        }
        return Ok(conjunction(terms));
    }
    Ok(join.on.clone())
}

pub(crate) fn source_scope(
    cat: &Catalog,
    from: &Option<TableRef>,
    bindings: &Bindings<'_>,
) -> Result<Scope> {
    let Some(tr) = from else {
        return Ok(Scope::default());
    };
    let label = crate::query::table_label(&tr.name, &tr.alias);
    let mut scope = Scope::default();
    for arg in tr.arguments.iter().flatten() {
        expression(arg, &scope, false, bindings)?;
    }
    scope = table_scope(
        crate::query::source_table(cat, bindings, &tr.name, tr.arguments.as_deref())?,
        &label,
    );
    let mut labels = vec![label.to_ascii_lowercase()];
    for join in &tr.joins {
        let label = crate::query::table_label(&join.table, &join.alias);
        if labels.iter().any(|l| l.eq_ignore_ascii_case(&label)) {
            return Err(Error::new(format!("duplicate table alias: {label}")));
        }
        labels.push(label.to_ascii_lowercase());
        for arg in join.arguments.iter().flatten() {
            expression(arg, &scope, false, bindings)?;
        }
        let right =
            crate::query::source_table(cat, bindings, &join.table, join.arguments.as_deref())?;
        let on = join_condition(join, &scope, right, &label)?;
        let right_scope = table_scope(right, &label);
        scope.entries.extend(right_scope.entries);
        if let Some(on) = &on {
            expression(on, &scope, false, bindings)?;
        }
    }
    Ok(scope)
}

fn column_position(expr: &Expr, scope: &Scope) -> Option<usize> {
    if let Expr::Column { table, name } = expr {
        scope.entries.iter().position(|(t, c, _, _)| {
            c.eq_ignore_ascii_case(name)
                && table
                    .as_ref()
                    .is_none_or(|wanted| crate::eval::table_label_matches(t, wanted))
        })
    } else {
        None
    }
}

fn normalized(expr: &Expr, scope: &Scope) -> Expr {
    let mut expr = expr.clone();
    normalize_columns(&mut expr, scope);
    expr
}

/// Structural equality after resolving unqualified column references, so `a`,
/// `t.a` and differently-cased spellings of one expression compare equal.
pub(crate) fn same_expression(a: &Expr, b: &Expr, scope: &Scope) -> bool {
    normalized(a, scope) == normalized(b, scope)
}

fn normalize_columns(expr: &mut Expr, scope: &Scope) {
    match expr {
        Expr::Column { table, name } => {
            if let Some((label, column, _, _)) =
                scope.entries.iter().find(|(label, column, _, _)| {
                    name.eq_ignore_ascii_case(column)
                        && table
                            .as_ref()
                            .is_none_or(|t| crate::eval::table_label_matches(label, t))
                })
            {
                *table = Some(label.to_ascii_lowercase());
                *name = column.to_ascii_lowercase();
            }
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => normalize_columns(expr, scope),
        Expr::Binary { left, right, .. } => {
            normalize_columns(left, scope);
            normalize_columns(right, scope);
        }
        Expr::Function { args, filter, .. } => {
            for arg in args {
                normalize_columns(arg, scope);
            }
            if let Some(filter) = filter {
                normalize_columns(filter, scope);
            }
        }
        Expr::Window(window) => {
            for arg in &mut window.args {
                normalize_columns(arg, scope);
            }
            if let Some(filter) = &mut window.filter {
                normalize_columns(filter, scope);
            }
            for arg in &mut window.partition_by {
                normalize_columns(arg, scope);
            }
            for order in &mut window.order_by {
                normalize_columns(&mut order.expr, scope);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            normalize_columns(expr, scope);
            normalize_columns(low, scope);
            normalize_columns(high, scope);
        }
        Expr::InList { expr, list, .. } => {
            normalize_columns(expr, scope);
            for arg in list {
                normalize_columns(arg, scope);
            }
        }
        Expr::Like { expr, pattern, .. } | Expr::Glob { expr, pattern, .. } => {
            normalize_columns(expr, scope);
            normalize_columns(pattern, scope);
        }
        Expr::Is { left, right, .. } => {
            normalize_columns(left, scope);
            normalize_columns(right, scope);
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            for expr in operand.iter_mut().chain(else_expr.iter_mut()) {
                normalize_columns(expr, scope);
            }
            for (when, then) in branches {
                normalize_columns(when, scope);
                normalize_columns(then, scope);
            }
        }
        _ => {}
    }
}

pub(crate) fn grouped(
    expr: &Expr,
    scope: &Scope,
    groups: &[Expr],
    bindings: &Bindings<'_>,
) -> Result<()> {
    if groups
        .iter()
        .any(|g| normalized(g, scope) == normalized(expr, scope))
    {
        return Ok(());
    }
    match expr {
        Expr::ScalarSubquery(query) | Expr::Exists(query) => {
            return crate::query::grouped_correlations(query, scope, groups, bindings);
        }
        Expr::InSubquery { query, .. } => {
            crate::query::grouped_correlations(query, scope, groups, bindings)?;
        }
        Expr::Function { name, args, .. } if is_aggregate_call(name, args.len()) => return Ok(()),
        Expr::Column { name, .. } => {
            let position = column_position(expr, scope);
            if groups
                .iter()
                .any(|g| position.is_some() && column_position(g, scope) == position)
            {
                return Ok(());
            }
            return Err(Error::new(format!(
                "column '{name}' must appear in GROUP BY or an aggregate"
            )));
        }
        _ => {}
    }
    for child in children(expr) {
        grouped(child, scope, groups, bindings)?;
    }
    Ok(())
}

pub(crate) fn select_clauses(
    sel: &Select,
    groups: &[Expr],
    having: Option<&Expr>,
    scope: &Scope,
    bindings: &Bindings<'_>,
) -> Result<()> {
    if let Some(expr) = &sel.where_clause {
        expression(expr, scope, false, bindings)?;
    }
    for group in groups {
        expression(group, scope, false, bindings)?;
    }
    if let Some(expr) = having {
        expression(expr, scope, true, bindings)?;
    }
    // LIMIT/OFFSET cannot refer to a row or an aggregate.
    for expr in sel.limit.iter().chain(sel.offset.iter()) {
        crate::query::validate_constant(expr, bindings)?;
    }
    Ok(())
}
