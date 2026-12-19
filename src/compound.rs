//! Flat compound SELECT evaluation; arms share the ordinary SELECT planner.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::ast::{CompoundOperator, CompoundSelect, Expr};
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::eval::{eval_const_int_bound, Scope};
use crate::exec::{plan_select, run_select, QueryResult};
use crate::params::Bindings;
use crate::query_limits::QueryLimits;
use crate::value::{Row, Value};

pub(crate) fn select_rows(
    cat: &Catalog,
    query: &CompoundSelect,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
) -> Result<QueryResult> {
    if query.operands.len() < 2 || query.operators.len() != query.operands.len() - 1 {
        return Err(Error::new(
            "compound SELECT requires operands separated by operators",
        ));
    }
    // Bind every arm before scanning any. Empty sources and runtime failures in
    // early arms cannot conceal invalid later arms or a malformed result tail.
    let mut plans = Vec::with_capacity(query.operands.len());
    for operand in &query.operands {
        if !operand.order_by.is_empty() || operand.limit.is_some() || operand.offset.is_some() {
            return Err(Error::new(
                "compound SELECT operands cannot have local tails",
            ));
        }
        plans.push(plan_select(cat, operand, bindings)?);
    }
    let columns = plans[0].names.clone();
    if plans.iter().any(|plan| plan.names.len() != columns.len()) {
        return Err(Error::new(
            "compound SELECT operands have unequal output width",
        ));
    }
    let mut ordering = Vec::new();
    for order in &query.order_by {
        let position = match &order.expr {
            Expr::Literal(Value::Integer(k)) => {
                if *k < 1 || *k as usize > columns.len() {
                    return Err(Error::new(format!(
                        "compound ORDER BY term out of range - should be between 1 and {}",
                        columns.len()
                    )));
                }
                *k as usize - 1
            }
            Expr::Column { table: None, name } => {
                let mut matches = columns
                    .iter()
                    .enumerate()
                    .filter(|(_, column)| column.eq_ignore_ascii_case(name));
                let position = matches.next().map(|(index, _)| index);
                if position.is_none() || matches.next().is_some() {
                    return Err(Error::new(format!(
                        "unknown or ambiguous compound ORDER BY output: {name}"
                    )));
                }
                position.expect("one output matched")
            }
            _ => {
                return Err(Error::new(
                    "compound ORDER BY requires an unqualified output name, alias or ordinal",
                ));
            }
        };
        ordering.push((position, order.desc));
    }
    for expr in query.limit.iter().chain(query.offset.iter()) {
        crate::validate::expression(expr, &Scope::default(), false, bindings)?;
    }
    let offset = query
        .offset
        .as_ref()
        .map(|expr| eval_const_int_bound(expr, bindings))
        .transpose()?
        .unwrap_or(0);
    let limit = query
        .limit
        .as_ref()
        .map(|expr| eval_const_int_bound(expr, bindings))
        .transpose()?;

    let mut rows: Vec<Row> = Vec::new();
    let mut bytes = 0usize;
    let execution = bindings.execution_limits();
    for (index, (operand, plan)) in query.operands.iter().zip(plans).enumerate() {
        let QueryResult::Select { rows: branch, .. } =
            run_select(cat, operand, plan, bindings, limits)?
        else {
            unreachable!("SELECT always produces rows");
        };
        // Apply each operator to the entire accumulated left side. A UNION
        // after UNION ALL must also remove duplicates already on the left.
        let operator = (index > 0).then(|| query.operators[index - 1]);
        if operator == Some(CompoundOperator::Union) {
            // Borrow row keys while choosing representatives: cloning complete
            // TEXT/BLOB payloads for a second hash set would double their memory.
            let mut keep = Vec::with_capacity(rows.len().saturating_add(branch.len()));
            let mut count = 0usize;
            bytes = 0;
            {
                let mut seen = HashSet::new();
                for row in rows.iter().chain(&branch) {
                    bindings.step(1)?;
                    let unique = !seen.contains(row);
                    if unique {
                        charge_row(limits, count, &mut bytes, row)?;
                        execution.check_rows(count.saturating_add(1), "compound output")?;
                        let mut total = 0;
                        execution.charge_bytes(&mut total, bytes, "compound output")?;
                        count += 1;
                        seen.insert(row);
                    }
                    keep.push(unique);
                }
            }
            let prior = std::mem::take(&mut rows);
            rows = Vec::with_capacity(count);
            for (row, keep) in prior.into_iter().chain(branch).zip(keep) {
                if keep {
                    rows.push(row);
                }
            }
        } else if matches!(
            operator,
            Some(
                CompoundOperator::Intersect
                    | CompoundOperator::IntersectAll
                    | CompoundOperator::Except
                    | CompoundOperator::ExceptAll
            )
        ) {
            let retain_right = matches!(
                operator,
                Some(CompoundOperator::Intersect | CompoundOperator::IntersectAll)
            );
            let all = matches!(
                operator,
                Some(CompoundOperator::IntersectAll | CompoundOperator::ExceptAll)
            );
            // Borrow both sides as keys so large TEXT/BLOB payloads are cloned
            // at most once. Plain INTERSECT/EXCEPT return distinct rows; the
            // ALL forms keep the minimum (INTERSECT) or remaining (EXCEPT)
            // count of each row.
            let mut kept: Vec<Row> = Vec::new();
            bytes = 0;
            {
                let mut seen: HashSet<&Row> = HashSet::new();
                let mut right: HashSet<&Row> = HashSet::new();
                let mut counts: HashMap<&Row, usize> = HashMap::new();
                if all {
                    for row in &branch {
                        *counts.entry(row).or_insert(0) += 1;
                    }
                } else {
                    for row in &branch {
                        right.insert(row);
                    }
                }
                for row in &rows {
                    bindings.step(1)?;
                    let keep = if all && retain_right {
                        match counts.get_mut(row) {
                            Some(remaining) if *remaining > 0 => {
                                *remaining -= 1;
                                true
                            }
                            _ => false,
                        }
                    } else if all {
                        match counts.get_mut(row) {
                            Some(remaining) if *remaining > 0 => {
                                *remaining -= 1;
                                false
                            }
                            _ => true,
                        }
                    } else {
                        right.contains(row) == retain_right && seen.insert(row)
                    };
                    if keep {
                        charge_row(limits, kept.len(), &mut bytes, row)?;
                        execution.check_rows(kept.len().saturating_add(1), "compound output")?;
                        let mut total = 0;
                        execution.charge_bytes(&mut total, bytes, "compound output")?;
                        kept.push(row.clone());
                    }
                }
            }
            rows = kept;
        } else {
            for row in branch {
                bindings.step(1)?;
                charge_row(limits, rows.len(), &mut bytes, &row)?;
                execution.check_rows(rows.len().saturating_add(1), "compound output")?;
                let mut total = 0;
                execution.charge_bytes(&mut total, bytes, "compound output")?;
                rows.push(row);
            }
        }
    }
    if !ordering.is_empty() {
        rows.sort_by(|left, right| {
            for &(position, desc) in &ordering {
                let cmp = left[position].cmp(&right[position]);
                if cmp != Ordering::Equal {
                    return if desc { cmp.reverse() } else { cmp };
                }
            }
            Ordering::Equal
        });
    }
    let start = offset.min(rows.len());
    let end = limit.map_or(rows.len(), |limit| {
        start.saturating_add(limit).min(rows.len())
    });
    let rows = rows.drain(start..end).collect();
    Ok(QueryResult::Select { columns, rows })
}

fn row_bytes(row: &Row) -> usize {
    row.iter()
        .map(crate::Value::payload_bytes)
        .fold(0usize, usize::saturating_add)
}

fn charge_row(limits: QueryLimits, current: usize, bytes: &mut usize, row: &Row) -> Result<()> {
    if current >= limits.max_intermediate_rows {
        return Err(Error::new("compound SELECT output row limit exceeded"));
    }
    *bytes = bytes.saturating_add(row_bytes(row));
    if *bytes > limits.max_intermediate_bytes {
        return Err(Error::new("compound SELECT output byte limit exceeded"));
    }
    Ok(())
}
