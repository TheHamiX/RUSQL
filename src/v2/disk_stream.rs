//! Fused single-source projections and global aggregates. Only final values
//! need a spill slot, even if the input row contains a large unused column.
use super::*;
use crate::eval::{expression_collation, filter_passes, is_aggregate_call, Aggregate};

struct Reduction<'a> {
    state: Result<Aggregate<'a>>,
    args: &'a [Expr],
    filter: Option<&'a Expr>,
    collation: Collation,
}
impl Reduction<'_> {
    fn visit(&mut self, scope: &Scope, b: &Bindings<'_>) -> Result<()> {
        let Ok(state) = &mut self.state else {
            return Ok(());
        };
        if !filter_passes(self.filter, scope, b)? {
            return Ok(());
        }
        let eval = |expr: &Expr| eval_expr_bound(expr, scope, None, b);
        match self.args {
            [Expr::Star] => state.add(&[], self.collation, b),
            [arg] => state.add(&[eval(arg)?], self.collation, b),
            [a, both] => state.add(&[eval(a)?, eval(both)?], self.collation, b),
            _ => Err(Error::new("invalid aggregate arguments")),
        }
    }
}

pub(super) fn simple(
    context: &Context<'_>,
    select: &Select,
    plan: &crate::exec::SelectPlan<'_>,
    b: &Bindings<'_>,
    prefix: Option<usize>,
    covering: Option<&crate::v2::plan::CoveringChoice>,
) -> Result<Option<Relation>> {
    let Some(from) = &select.from else {
        return Ok(None);
    };
    if !from.joins.is_empty()
        || !plan.group_by.is_empty()
        || plan.having.is_some()
        || select.distinct
        || ((select.limit.is_some() || select.offset.is_some())
            && (plan.aggregated || (prefix.is_none() && plan.order_by.is_empty())))
    {
        return Ok(None);
    }
    let ordered = if plan.order_by.is_empty() {
        None
    } else {
        if prefix.is_none() && select.limit.is_none() {
            return Ok(None);
        }
        let Some((page, rows)) = context.primary_page(select, plan, b)? else {
            return Ok(None);
        };
        let partial = covering.is_some_and(|choice| choice.index.where_clause.is_some());
        if covering.is_some() && (!page.key_only || partial) {
            return Ok(None);
        }
        Some(rows)
    };
    let table = context.source_table(&from.name, from.arguments.as_deref())?;
    let label = crate::query::table_label(&from.name, &from.alias);
    let mut scope = crate::validate::table_scope(table, &label);
    let mut reductions = Vec::new();
    let mut positions = Vec::new();
    for projection in &plan.projections {
        match projection.expr.as_ref() {
            Expr::Column {
                table: qualifier,
                name,
            } if !plan.aggregated
                && qualifier
                    .as_ref()
                    .is_none_or(|q| q.eq_ignore_ascii_case(&label)) =>
            {
                let Some(index) = table.column_index(name) else {
                    return Ok(None);
                };
                positions.push(index);
            }
            Expr::Function {
                name,
                args,
                filter,
                distinct: false,
            } if plan.aggregated && is_aggregate_call(name, args.len()) => {
                reductions.push(Reduction {
                    state: Aggregate::new(&name.to_ascii_lowercase(), args, b),
                    args,
                    filter: filter.as_deref(),
                    collation: expression_collation(&args[0], &scope),
                });
            }
            _ => return Ok(None),
        }
    }
    let budget = crate::query_limits::QueryBudget::new(context.limits);
    let mut bytes = 0;
    let mut output = builder(context.config, b)?;
    let mut offset = select
        .offset
        .as_ref()
        .map(|e| eval_const_int_bound(e, b))
        .transpose()?
        .unwrap_or(0);
    let mut remaining = select
        .limit
        .as_ref()
        .map(|e| eval_const_int_bound(e, b))
        .transpose()?
        .unwrap_or(usize::MAX)
        .min(prefix.unwrap_or(usize::MAX));
    if !plan.aggregated && remaining == 0 {
        return Ok(Some(output.finish()?));
    }
    let mut filter_error = None;
    let candidates = match ordered {
        Some(rows) => rows,
        None => base_candidates(context, select, from, &label, b, covering)?,
    };
    for (index, row) in candidates.enumerate() {
        b.step(2)?;
        let (_, row) = row?;
        budget.check_row_push(index)?;
        budget.charge_bytes(&mut bytes, payload(&row))?;
        if row.len() != scope.entries.len() {
            return Err(Error::new("invalid source row width"));
        }
        if filter_error.is_some() {
            continue;
        }
        for (entry, value) in scope.entries.iter_mut().zip(row) {
            entry.2 = value;
        }
        match filter_passes(select.where_clause.as_ref(), &scope, b) {
            Ok(false) => continue,
            Err(error) => {
                filter_error = Some(error);
                continue;
            }
            Ok(true) => {}
        }
        if plan.aggregated {
            for reduction in &mut reductions {
                // Report errors in projection order, after source and WHERE.
                if let Err(error) = reduction.visit(&scope, b) {
                    reduction.state = Err(error);
                }
            }
        } else {
            if offset != 0 {
                offset -= 1;
                continue;
            }
            b.step(positions.len() as u64 + 1)?;
            let values = positions
                .iter()
                .map(|&i| scope.entries[i].2.clone())
                .collect::<Row>();
            output.push(&values)?;
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
    }
    if let Some(error) = filter_error {
        return Err(error);
    }
    if plan.aggregated {
        b.step(reductions.len() as u64 + 1)?;
        let values = reductions
            .into_iter()
            .map(|r| r.state.map(Aggregate::finish))
            .collect::<Result<Row>>()?;
        output.push(&values)?;
    }
    Ok(Some(output.finish()?))
}
