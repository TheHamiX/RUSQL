//! Render read-query AST back to SQL for persisted view definitions.

use crate::ast::*;
use crate::error::{Error, Result};
use crate::value::Value;

pub(crate) fn view_sql(view: &crate::catalog::ViewDef) -> Result<String> {
    let mut out = format!("CREATE VIEW {}", quote(&view.name));
    if !view.columns.is_empty() {
        out.push_str(&format!(
            " ({})",
            view.columns
                .iter()
                .map(|column| quote(column))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out.push_str(" AS ");
    out.push_str(&statement_sql(&view.query)?);
    out.push(';');
    Ok(out)
}

pub(crate) fn trigger_sql(trigger: &crate::catalog::TriggerDef) -> Result<String> {
    let mut out = format!("CREATE TRIGGER {}", quote(&trigger.name));
    out.push_str(match trigger.timing {
        TriggerTiming::Before => " BEFORE ",
        TriggerTiming::After => " AFTER ",
        TriggerTiming::InsteadOf => " INSTEAD OF ",
    });
    match &trigger.event {
        TriggerEvent::Insert => out.push_str("INSERT"),
        TriggerEvent::Delete => out.push_str("DELETE"),
        TriggerEvent::Update(columns) => {
            out.push_str("UPDATE");
            if !columns.is_empty() {
                out.push_str(&format!(
                    " OF {}",
                    columns
                        .iter()
                        .map(|column| quote(column))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
    out.push_str(&format!(" ON {}", quote(&trigger.table)));
    if let Some(when) = &trigger.when {
        out.push_str(&format!(" WHEN {}", expr_sql(when)?));
    }
    out.push_str(" BEGIN ");
    for statement in &trigger.body {
        out.push_str(&statement_sql(statement)?);
        out.push_str("; ");
    }
    out.push_str("END");
    Ok(out)
}

fn tail_dml_sql(
    order_by: &[OrderBy],
    limit: &Option<Expr>,
    offset: &Option<Expr>,
) -> Result<String> {
    tail_sql(order_by, limit, offset)
}

fn returning_sql(items: &[SelectItem]) -> Result<String> {
    if items.is_empty() {
        return Ok(String::new());
    }
    let rendered = items
        .iter()
        .map(|item| match item {
            SelectItem::Star => Ok("*".to_string()),
            SelectItem::QualifiedStar(table) => Ok(format!("{}.*", quote(table))),
            SelectItem::Expr { expr, alias } => Ok(match alias {
                Some(alias) => format!("{} AS {}", expr_sql(expr)?, quote(alias)),
                None => expr_sql(expr)?,
            }),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(format!(" RETURNING {}", rendered.join(", ")))
}

fn insert_sql(
    table: &str,
    columns: &[String],
    source: &str,
    or_conflict: &Option<ConflictAlgorithm>,
    on_conflict: Option<&OnConflict>,
    returning: &[SelectItem],
) -> Result<String> {
    let mut out = String::from("INSERT");
    if let Some(algorithm) = or_conflict {
        out.push_str(" OR ");
        out.push_str(match algorithm {
            ConflictAlgorithm::Rollback => "ROLLBACK",
            ConflictAlgorithm::Abort => "ABORT",
            ConflictAlgorithm::Fail => "FAIL",
            ConflictAlgorithm::Ignore => "IGNORE",
            ConflictAlgorithm::Replace => "REPLACE",
        });
    }
    out.push_str(" INTO ");
    out.push_str(&quote(table));
    if !columns.is_empty() {
        out.push_str(&format!(
            " ({})",
            columns
                .iter()
                .map(|column| quote(column))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out.push(' ');
    out.push_str(source);
    if let Some(on_conflict) = on_conflict {
        out.push_str(" ON CONFLICT");
        if !on_conflict.target.is_empty() {
            out.push_str(&format!(
                " ({})",
                on_conflict
                    .target
                    .iter()
                    .map(|column| quote(column))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        match &on_conflict.action {
            OnConflictAction::Nothing => out.push_str(" DO NOTHING"),
            OnConflictAction::Update {
                assignments,
                where_clause,
            } => {
                let rendered = assignments
                    .iter()
                    .map(|(column, value)| Ok(format!("{} = {}", quote(column), expr_sql(value)?)))
                    .collect::<Result<Vec<_>>>()?;
                out.push_str(&format!(" DO UPDATE SET {}", rendered.join(", ")));
                if let Some(where_clause) = where_clause {
                    out.push_str(&format!(" WHERE {}", expr_sql(where_clause)?));
                }
            }
        }
    }
    out.push_str(&returning_sql(returning)?);
    Ok(out)
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Boolean(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Integer(n) => n.to_string(),
        Value::Real(f) if f.is_finite() => {
            let text = f.to_string();
            if text.contains(['.', 'e', 'E']) {
                text
            } else {
                format!("{text}.0")
            }
        }
        Value::Real(f) => format!("CAST('{f}' AS REAL)"),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Blob(bytes) => {
            use std::fmt::Write;
            let mut out = String::from("X'");
            for byte in bytes {
                write!(out, "{byte:02X}").expect("write to String");
            }
            out.push('\'');
            out
        }
    }
}

pub(crate) fn expr_sql(expr: &Expr) -> Result<String> {
    Ok(match expr {
        Expr::Literal(value) => literal(value),
        Expr::Parameter(p) => p.spelling.clone(),
        Expr::Column { table, name } => match table {
            Some(table) => format!("{}.{}", quote(table), quote(name)),
            None => quote(name),
        },
        Expr::Star => "*".into(),
        Expr::Unary { op, expr } => format!(
            "{}{}",
            match op {
                UnaryOp::Neg => "-",
                UnaryOp::Not => "NOT ",
                UnaryOp::BitNot => "~",
            },
            wrap(expr)?
        ),
        Expr::Binary { left, op, right } => format!(
            "{} {} {}",
            wrap(left)?,
            match op {
                BinaryOp::Add => "+",
                BinaryOp::Sub => "-",
                BinaryOp::Mul => "*",
                BinaryOp::Div => "/",
                BinaryOp::Mod => "%",
                BinaryOp::Concat => "||",
                BinaryOp::JsonArrow => "->",
                BinaryOp::JsonArrowText => "->>",
                BinaryOp::Eq => "=",
                BinaryOp::Neq => "!=",
                BinaryOp::Lt => "<",
                BinaryOp::LtEq => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::GtEq => ">=",
                BinaryOp::And => "AND",
                BinaryOp::Or => "OR",
                BinaryOp::BitAnd => "&",
                BinaryOp::BitOr => "|",
                BinaryOp::Shl => "<<",
                BinaryOp::Shr => ">>",
            },
            wrap(right)?
        ),
        Expr::IsNull { expr, negated } => format!(
            "{} IS {}NULL",
            wrap(expr)?,
            if *negated { "NOT " } else { "" }
        ),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => format!(
            "{} {}BETWEEN {} AND {}",
            wrap(expr)?,
            if *negated { "NOT " } else { "" },
            wrap(low)?,
            wrap(high)?
        ),
        Expr::InList {
            expr,
            list,
            negated,
        } => format!(
            "{} {}IN ({})",
            wrap(expr)?,
            if *negated { "NOT " } else { "" },
            list.iter()
                .map(expr_sql)
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        ),
        Expr::InSubquery {
            expr,
            query,
            negated,
        } => format!(
            "{} {}IN ({})",
            wrap(expr)?,
            if *negated { "NOT " } else { "" },
            statement_sql(query)?
        ),
        Expr::Like {
            expr,
            pattern,
            negated,
        } => format!(
            "{} {}LIKE {}",
            wrap(expr)?,
            if *negated { "NOT " } else { "" },
            wrap(pattern)?
        ),
        Expr::Glob {
            expr,
            pattern,
            negated,
        } => format!(
            "{} {}GLOB {}",
            wrap(expr)?,
            if *negated { "NOT " } else { "" },
            wrap(pattern)?
        ),
        Expr::Is {
            left,
            right,
            negated,
        } => format!(
            "{} IS {} {}",
            wrap(left)?,
            if *negated { "NOT" } else { "" },
            wrap(right)?
        ),
        Expr::Function {
            name,
            args,
            distinct,
            filter,
        } => {
            let mut out = format!(
                "{}({}{})",
                name,
                if *distinct { "DISTINCT " } else { "" },
                args.iter()
                    .map(expr_sql)
                    .collect::<Result<Vec<_>>>()?
                    .join(", ")
            );
            if let Some(filter) = filter {
                out.push_str(&format!(" FILTER (WHERE {})", expr_sql(filter)?));
            }
            out
        }
        Expr::Window(window) => {
            let mut out = format!(
                "{}({}{})",
                window.name,
                if window.distinct { "DISTINCT " } else { "" },
                window
                    .args
                    .iter()
                    .map(expr_sql)
                    .collect::<Result<Vec<_>>>()?
                    .join(", ")
            );
            if let Some(filter) = &window.filter {
                out.push_str(&format!(" FILTER (WHERE {})", expr_sql(filter)?));
            }
            out.push_str(" OVER (");
            if !window.partition_by.is_empty() {
                out.push_str("PARTITION BY ");
                out.push_str(
                    &window
                        .partition_by
                        .iter()
                        .map(expr_sql)
                        .collect::<Result<Vec<_>>>()?
                        .join(", "),
                );
            }
            if !window.order_by.is_empty() {
                if !window.partition_by.is_empty() {
                    out.push(' ');
                }
                out.push_str("ORDER BY ");
                out.push_str(&order_sql(&window.order_by)?);
            }
            if let Some(frame) = &window.frame {
                if !window.partition_by.is_empty() || !window.order_by.is_empty() {
                    out.push(' ');
                }
                out.push_str(match frame.units {
                    WindowFrameUnits::Rows => "ROWS ",
                    WindowFrameUnits::Range => "RANGE ",
                    WindowFrameUnits::Groups => "GROUPS ",
                });
                let bound = |b: &WindowFrameBound| match b {
                    WindowFrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
                    WindowFrameBound::Preceding(n) => format!("{n} PRECEDING"),
                    WindowFrameBound::CurrentRow => "CURRENT ROW".to_string(),
                    WindowFrameBound::Following(n) => format!("{n} FOLLOWING"),
                    WindowFrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
                };
                out.push_str(&format!(
                    "BETWEEN {} AND {}",
                    bound(&frame.start),
                    bound(&frame.end)
                ));
                out.push_str(match frame.exclude {
                    WindowFrameExclude::NoOthers => "",
                    WindowFrameExclude::CurrentRow => " EXCLUDE CURRENT ROW",
                    WindowFrameExclude::Group => " EXCLUDE GROUP",
                    WindowFrameExclude::Ties => " EXCLUDE TIES",
                });
            }
            out.push(')');
            out
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let mut out = "CASE".to_string();
            if let Some(operand) = operand {
                out.push(' ');
                out.push_str(&expr_sql(operand)?);
            }
            for (when, then) in branches {
                out.push_str(&format!(
                    " WHEN {} THEN {}",
                    expr_sql(when)?,
                    expr_sql(then)?
                ));
            }
            if let Some(other) = else_expr {
                out.push_str(&format!(" ELSE {}", expr_sql(other)?));
            }
            out.push_str(" END");
            out
        }
        Expr::Cast { expr, to } => format!("CAST({} AS {})", expr_sql(expr)?, to.name()),
        Expr::Collate { expr, collation } => {
            format!("{} COLLATE {}", wrap(expr)?, collation.name())
        }
        Expr::ScalarSubquery(query) => format!("({})", statement_sql(query)?),
        Expr::Exists(query) => format!("EXISTS ({})", statement_sql(query)?),
    })
}

fn wrap(expr: &Expr) -> Result<String> {
    match expr {
        Expr::Binary { .. }
        | Expr::Unary { .. }
        | Expr::Is { .. }
        | Expr::Glob { .. }
        | Expr::Like { .. } => Ok(format!("({})", expr_sql(expr)?)),
        _ => expr_sql(expr),
    }
}

fn order_sql(terms: &[OrderBy]) -> Result<String> {
    Ok(terms
        .iter()
        .map(|order| {
            Ok(format!(
                "{} {}",
                expr_sql(&order.expr)?,
                if order.desc { "DESC" } else { "ASC" }
            ))
        })
        .collect::<Result<Vec<_>>>()?
        .join(", "))
}

fn tail_sql(order_by: &[OrderBy], limit: &Option<Expr>, offset: &Option<Expr>) -> Result<String> {
    let mut out = String::new();
    if !order_by.is_empty() {
        out.push_str(" ORDER BY ");
        out.push_str(&order_sql(order_by)?);
    }
    if let Some(limit) = limit {
        out.push_str(" LIMIT ");
        out.push_str(&expr_sql(limit)?);
        if let Some(offset) = offset {
            out.push_str(" OFFSET ");
            out.push_str(&expr_sql(offset)?);
        }
    } else if offset.is_some() {
        return Err(Error::new("OFFSET requires LIMIT in stored query"));
    }
    Ok(out)
}

fn source_sql(name: &str, args: Option<&[Expr]>, alias: &Option<String>) -> Result<String> {
    let mut sql = quote(name);
    if let Some(args) = args {
        sql.push('(');
        sql.push_str(
            &args
                .iter()
                .map(expr_sql)
                .collect::<Result<Vec<_>>>()?
                .join(", "),
        );
        sql.push(')');
    }
    if let Some(alias) = alias
        .as_ref()
        .filter(|alias| !alias.eq_ignore_ascii_case(name))
    {
        sql.push_str(" AS ");
        sql.push_str(&quote(alias));
    }
    Ok(sql)
}

fn table_ref_sql(from: &TableRef) -> Result<String> {
    let mut out = source_sql(&from.name, from.arguments.as_deref(), &from.alias)?;
    for join in &from.joins {
        out.push(' ');
        if join.natural {
            out.push_str("NATURAL ");
        }
        out.push_str(match join.kind {
            JoinKind::Inner => "INNER JOIN ",
            JoinKind::Left => "LEFT JOIN ",
            JoinKind::Cross => "CROSS JOIN ",
        });
        out.push_str(&source_sql(
            &join.table,
            join.arguments.as_deref(),
            &join.alias,
        )?);
        if !join.using.is_empty() {
            out.push_str(" USING (");
            out.push_str(
                &join
                    .using
                    .iter()
                    .map(|column| quote(column))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            out.push(')');
        } else if let Some(on) = &join.on {
            out.push_str(" ON ");
            out.push_str(&expr_sql(on)?);
        }
    }
    Ok(out)
}

fn select_sql(select: &Select) -> Result<String> {
    let mut out = "SELECT ".to_string();
    if select.distinct {
        out.push_str("DISTINCT ");
    }
    let items = select
        .projections
        .iter()
        .map(|item| match item {
            SelectItem::Star => Ok("*".to_string()),
            SelectItem::QualifiedStar(table) => Ok(format!("{}.*", quote(table))),
            SelectItem::Expr { expr, alias } => Ok(match alias {
                Some(alias) => format!("{} AS {}", expr_sql(expr)?, quote(alias)),
                None => expr_sql(expr)?,
            }),
        })
        .collect::<Result<Vec<_>>>()?;
    out.push_str(&items.join(", "));
    if let Some(from) = &select.from {
        out.push_str(" FROM ");
        out.push_str(&table_ref_sql(from)?);
    }
    if let Some(where_clause) = &select.where_clause {
        out.push_str(" WHERE ");
        out.push_str(&expr_sql(where_clause)?);
    }
    if !select.group_by.is_empty() {
        out.push_str(" GROUP BY ");
        out.push_str(
            &select
                .group_by
                .iter()
                .map(expr_sql)
                .collect::<Result<Vec<_>>>()?
                .join(", "),
        );
    }
    if let Some(having) = &select.having {
        out.push_str(" HAVING ");
        out.push_str(&expr_sql(having)?);
    }
    Ok(out)
}

fn compound_operator_sql(op: CompoundOperator) -> &'static str {
    match op {
        CompoundOperator::Union => " UNION ",
        CompoundOperator::UnionAll => " UNION ALL ",
        CompoundOperator::Intersect => " INTERSECT ",
        CompoundOperator::IntersectAll => " INTERSECT ALL ",
        CompoundOperator::Except => " EXCEPT ",
        CompoundOperator::ExceptAll => " EXCEPT ALL ",
    }
}

/// Render a read query. DDL and DML statements are rejected.
pub(crate) fn statement_sql(statement: &Statement) -> Result<String> {
    match statement {
        Statement::Select(select) => Ok(format!(
            "{}{}",
            select_sql(select)?,
            tail_sql(&select.order_by, &select.limit, &select.offset)?
        )),
        Statement::CompoundSelect(compound) => {
            let mut out = String::new();
            for (index, operand) in compound.operands.iter().enumerate() {
                if index > 0 {
                    let op = compound
                        .operators
                        .get(index - 1)
                        .ok_or_else(|| Error::new("compound query has missing operators"))?;
                    out.push_str(compound_operator_sql(*op));
                }
                out.push_str(&select_sql(operand)?);
            }
            out.push_str(&tail_sql(
                &compound.order_by,
                &compound.limit,
                &compound.offset,
            )?);
            Ok(out)
        }
        Statement::Values {
            rows,
            order_by,
            limit,
            offset,
        } => {
            let mut out = "VALUES ".to_string();
            let rendered = rows
                .iter()
                .map(|row| {
                    Ok(format!(
                        "({})",
                        row.iter()
                            .map(expr_sql)
                            .collect::<Result<Vec<_>>>()?
                            .join(", ")
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            out.push_str(&rendered.join(", "));
            out.push_str(&tail_sql(order_by, limit, offset)?);
            Ok(out)
        }
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            let recursive = matches!(statement, Statement::WithRecursive { .. });
            let mut out = if recursive {
                "WITH RECURSIVE "
            } else {
                "WITH "
            }
            .to_string();
            let rendered = ctes
                .iter()
                .map(|cte| {
                    let mut part = quote(&cte.name);
                    if !cte.columns.is_empty() {
                        part.push_str(&format!(
                            " ({})",
                            cte.columns
                                .iter()
                                .map(|column| quote(column))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    part.push_str(&format!(" AS ({})", statement_sql(&cte.query)?));
                    Ok(part)
                })
                .collect::<Result<Vec<_>>>()?;
            out.push_str(&rendered.join(", "));
            out.push(' ');
            out.push_str(&statement_sql(body)?);
            Ok(out)
        }
        Statement::Derived(query) => statement_sql(query),
        Statement::Insert {
            table,
            columns,
            rows,
            or_conflict,
            on_conflict,
            returning,
        } => {
            let rendered = rows
                .iter()
                .map(|row| {
                    Ok(format!(
                        "({})",
                        row.iter()
                            .map(expr_sql)
                            .collect::<Result<Vec<_>>>()?
                            .join(", ")
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            insert_sql(
                table,
                columns,
                &format!("VALUES {}", rendered.join(", ")),
                or_conflict,
                on_conflict.as_ref(),
                returning,
            )
        }
        Statement::InsertSelect {
            table,
            columns,
            query,
            or_conflict,
            on_conflict,
            returning,
        } => insert_sql(
            table,
            columns,
            &statement_sql(query)?,
            or_conflict,
            on_conflict.as_ref(),
            returning,
        ),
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
            let rendered = assignments
                .iter()
                .map(|(column, value)| Ok(format!("{} = {}", quote(column), expr_sql(value)?)))
                .collect::<Result<Vec<_>>>()?;
            let mut out = format!("UPDATE {}", quote(table));
            if let Some(alias) = alias {
                out.push_str(&format!(" AS {}", quote(alias)));
            }
            out.push_str(&format!(" SET {}", rendered.join(", ")));
            if let Some(from) = from {
                out.push_str(" FROM ");
                out.push_str(&table_ref_sql(from)?);
            }
            if let Some(where_clause) = where_clause {
                out.push_str(&format!(" WHERE {}", expr_sql(where_clause)?));
            }
            out.push_str(&tail_dml_sql(order_by, limit, offset)?);
            out.push_str(&returning_sql(returning)?);
            Ok(out)
        }
        Statement::Delete {
            table,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        } => {
            let mut out = format!("DELETE FROM {}", quote(table));
            if let Some(where_clause) = where_clause {
                out.push_str(&format!(" WHERE {}", expr_sql(where_clause)?));
            }
            out.push_str(&tail_dml_sql(order_by, limit, offset)?);
            out.push_str(&returning_sql(returning)?);
            Ok(out)
        }
        Statement::CreateTableAs {
            name,
            if_not_exists,
            temporary,
            query,
        } => Ok(format!(
            "CREATE {}TABLE {}{} AS {}",
            if *temporary { "TEMP " } else { "" },
            if *if_not_exists { "IF NOT EXISTS " } else { "" },
            quote(name),
            statement_sql(query)?
        )),
        _ => Err(Error::new("stored query must be a read query")),
    }
}
