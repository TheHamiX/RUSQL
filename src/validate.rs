//! Bind expressions before scanning so empty tables cannot hide invalid SQL.
use crate::ast::{Expr, Select, TableRef};
use crate::catalog::{Catalog, Table};
use crate::error::{Error, Result};
use crate::eval::{is_aggregate_name, validate_function, Scope};
use crate::params::Bindings;
use crate::value::Value;
use std::rc::Rc;

pub(crate) fn table_scope(table: &Table, label: &str) -> Scope {
    let label: Rc<str> = Rc::from(label);
    Scope {
        entries: table
            .columns
            .iter()
            .map(|c| (label.clone(), Rc::from(c.name.as_str()), Value::Null))
            .collect(),
    }
}

pub(crate) fn children(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            vec![expr]
        }
        Expr::Binary { left, right, .. } => vec![left, right],
        Expr::Function { args, .. } => args.iter().collect(),
        Expr::Between {
            expr, low, high, ..
        } => vec![expr, low, high],
        Expr::InList { expr, list, .. } => {
            std::iter::once(expr.as_ref()).chain(list.iter()).collect()
        }
        Expr::InSubquery { expr, .. } => vec![expr],
        Expr::Like { expr, pattern, .. } => vec![expr, pattern],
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
        } => {
            let aggregate = is_aggregate_name(name);
            if aggregate && !allow_aggregate {
                return Err(Error::new(format!(
                    "aggregate function {name}() is not allowed here"
                )));
            }
            let star = args.iter().any(|e| matches!(e, Expr::Star));
            validate_function(name, args.len(), *distinct, star)?;
            if star {
                return Ok(());
            }
            for arg in args {
                expression(arg, scope, allow_aggregate && !aggregate, bindings)?;
            }
            return Ok(());
        }
        _ => {}
    }
    for child in children(expr) {
        expression(child, scope, allow_aggregate, bindings)?;
    }
    Ok(())
}

pub(crate) fn source_scope(
    cat: &Catalog,
    from: &Option<TableRef>,
    bindings: &Bindings<'_>,
) -> Result<Scope> {
    let Some(tr) = from else {
        return Ok(Scope::default());
    };
    let label = tr.alias.as_deref().unwrap_or(&tr.name);
    let mut scope = table_scope(crate::query::table(cat, bindings, &tr.name)?, label);
    let mut labels = vec![label.to_ascii_lowercase()];
    for join in &tr.joins {
        let label = join.alias.as_deref().unwrap_or(&join.table);
        if labels.iter().any(|l| l.eq_ignore_ascii_case(label)) {
            return Err(Error::new(format!("duplicate table alias: {label}")));
        }
        labels.push(label.to_ascii_lowercase());
        scope
            .entries
            .extend(table_scope(crate::query::table(cat, bindings, &join.table)?, label).entries);
        if let Some(on) = &join.on {
            expression(on, &scope, false, bindings)?;
        }
    }
    Ok(scope)
}

fn column_position(expr: &Expr, scope: &Scope) -> Option<usize> {
    if let Expr::Column { table, name } = expr {
        scope.entries.iter().position(|(t, c, _)| {
            c.eq_ignore_ascii_case(name)
                && table
                    .as_ref()
                    .is_none_or(|wanted| wanted.eq_ignore_ascii_case(t))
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
            if let Some((label, column, _)) = scope.entries.iter().find(|(label, column, _)| {
                name.eq_ignore_ascii_case(column)
                    && table.as_ref().is_none_or(|t| t.eq_ignore_ascii_case(label))
            }) {
                *table = Some(label.to_ascii_lowercase());
                *name = column.to_ascii_lowercase();
            }
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            normalize_columns(expr, scope)
        }
        Expr::Binary { left, right, .. } => {
            normalize_columns(left, scope);
            normalize_columns(right, scope);
        }
        Expr::Function { args, .. } => {
            for arg in args {
                normalize_columns(arg, scope);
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
        Expr::Like { expr, pattern, .. } => {
            normalize_columns(expr, scope);
            normalize_columns(pattern, scope);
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
        Expr::Function { name, .. } if is_aggregate_name(name) => return Ok(()),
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

pub(crate) fn select_clauses(sel: &Select, scope: &Scope, bindings: &Bindings<'_>) -> Result<()> {
    if let Some(expr) = &sel.where_clause {
        expression(expr, scope, false, bindings)?;
    }
    for group in &sel.group_by {
        expression(group, scope, false, bindings)?;
    }
    if let Some(expr) = &sel.having {
        expression(expr, scope, true, bindings)?;
    }
    // LIMIT/OFFSET cannot refer to a row or an aggregate.
    for expr in sel.limit.iter().chain(sel.offset.iter()) {
        crate::query::validate_constant(expr, bindings)?;
    }
    Ok(())
}
