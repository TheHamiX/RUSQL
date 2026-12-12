//! Full read dialect over schema-only catalogs and restartable disk row scans.
//! Every cardinality-dependent relation lives in spill files; only a source row,
//! one group accumulator, and the external sort's configured buffers are owned.
use super::spill::{Config, Relation, RelationBuilder};
use crate::ast::{
    BinaryOp, CommonTableExpr, CompoundOperator, CompoundSelect, Expr, JoinKind, Select, Statement,
};
use crate::catalog::{Catalog, Table};
use crate::eval::{eval_const_int_bound, eval_expr_bound, sql_truthy, Scope};
use crate::params::{self, Bindings};
use crate::{Error, QueryLimits, QueryResult, Result, Row, Value};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;

/// The catalog supplies descriptors only. Scans must retain their immutable
/// statement snapshot, use stable row order, and decode rows incrementally.
pub type RowScan<'a> = Box<dyn Iterator<Item = Result<(u64, Row)>> + 'a>;
pub trait DiskRead {
    fn catalog(&self) -> &Catalog;
    fn scan(&self, table: &str) -> Result<RowScan<'_>>;
    /// Optional exact-key candidate scan in stable source order. Implementations
    /// must return a superset of matches under Value's SQL equality; predicates
    /// are rechecked by the executor. None requests the ordinary full scan.
    fn probe(
        &self,
        _table: &str,
        _columns: &[String],
        _key: &[Value],
    ) -> Result<Option<RowScan<'_>>> {
        Ok(None)
    }
}

/// A completed disk relation. Iteration and clones retain its scratch files.
pub struct DiskQuery {
    pub columns: Vec<String>,
    pub rows: Relation,
}

/// Prepare and execute a single parameterized read without collecting its rows.
pub fn query(
    source: &dyn DiskRead,
    sql: &str,
    values: &[Value],
    limits: QueryLimits,
    config: Config,
) -> Result<DiskQuery> {
    let prepared = crate::PreparedStatement::parse(sql)?;
    let positional = Bindings::positional(&prepared.inner.parameters, values)?;
    let control = crate::execution::ExecutionControl::new(
        crate::ExecutionLimits::default(),
        crate::CancellationToken::new(),
    );
    let bindings = Bindings::Controlled {
        bindings: &positional,
        control: &control,
    };
    relation(source, &prepared.inner.statement, &bindings, limits, config)
}

struct Local {
    table: Table,
    rows: Option<Relation>,
}
pub(crate) struct Context<'a> {
    source: &'a dyn DiskRead,
    parent: Option<&'a Context<'a>>,
    tables: BTreeMap<String, Option<Local>>,
    limits: QueryLimits,
    config: Config,
    depth: usize,
}
impl<'a> Context<'a> {
    fn child(&'a self) -> Result<Self> {
        if self.depth >= 64 {
            return Err(Error::new("query nesting exceeds depth limit of 64"));
        }
        Ok(Self {
            source: self.source,
            parent: Some(self),
            tables: BTreeMap::new(),
            limits: self.limits,
            config: self.config,
            depth: self.depth + 1,
        })
    }
    fn local(&self, name: &str) -> Result<Option<&Local>> {
        let name = name.to_ascii_lowercase();
        let mut context = Some(self);
        while let Some(current) = context {
            if let Some(local) = current.tables.get(&name) {
                return local.as_ref().map(Some).ok_or_else(|| {
                    Error::new(format!("recursive or forward CTE reference: {name}"))
                });
            }
            context = current.parent;
        }
        Ok(None)
    }
    pub(crate) fn table(&self, name: &str) -> Result<&Table> {
        match self.local(name)? {
            Some(local) => Ok(&local.table),
            None => self.source.catalog().get_table(name),
        }
    }
    fn scan(&self, name: &str) -> Result<RowScan<'_>> {
        if let Some(local) = self.local(name)? {
            let rows = local
                .rows
                .as_ref()
                .ok_or_else(|| Error::new("CTE is not materialized"))?;
            return Ok(Box::new(
                rows.iter()?
                    .enumerate()
                    .map(|(id, row)| row.map(|row| (id as u64, row))),
            ));
        }
        self.source.scan(name)
    }
    pub(crate) fn eval_subquery(
        &self,
        expression: &Expr,
        scope: &Scope,
        group: Option<&[Scope]>,
        bindings: &Bindings<'_>,
    ) -> Result<Value> {
        let query = match expression {
            Expr::ScalarSubquery(q) | Expr::Exists(q) | Expr::InSubquery { query: q, .. } => q,
            _ => return Err(Error::new("expected subquery expression")),
        };
        let existence;
        let query = if matches!(expression, Expr::Exists(_)) {
            existence = crate::query::existence_query(query);
            &existence
        } else {
            query.as_ref()
        };
        crate::query::with_outer(bindings, Some(scope), false, |bound| {
            let child = self.child()?;
            let disk = Bindings::Disk {
                bindings: bound,
                context: &child,
            };
            let output = run(&child, query, &disk)?;
            if matches!(expression, Expr::Exists(_)) {
                return Ok(Value::Boolean(!output.rows.is_empty()));
            }
            if output.columns.len() != 1 {
                return Err(Error::new(
                    "scalar/IN subquery must return exactly one column",
                ));
            }
            if let Expr::InSubquery { expr, negated, .. } = expression {
                // Retain the scalar engine's evaluation order and NULL rules.
                let value = eval_expr_bound(expr, scope, group, bindings)?;
                if output.rows.is_empty() {
                    return Ok(Value::Boolean(*negated));
                }
                let mut null = value.is_null();
                for row in output.rows.iter()? {
                    bindings.step(1)?;
                    let row = row?;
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
                if output.rows.len() > 1 {
                    return Err(Error::new("scalar subquery returned more than one row"));
                }
                Ok(output
                    .rows
                    .iter()?
                    .next()
                    .transpose()?
                    .map_or(Value::Null, |mut row| row.remove(0)))
            }
        })
    }
}

fn builder(config: Config, bindings: &Bindings<'_>) -> Result<RelationBuilder> {
    RelationBuilder::with_cancellation(config, bindings.cancellation_token())
}
fn empty(config: Config, bindings: &Bindings<'_>) -> Result<Relation> {
    builder(config, bindings)?.finish()
}

pub(crate) fn relation(
    source: &dyn DiskRead,
    statement: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    config: Config,
) -> Result<DiskQuery> {
    if !crate::query::is_read(statement) {
        return Err(Error::new("disk query requires a read statement"));
    }
    params::preflight(statement, bindings)?;
    let context = Context {
        source,
        parent: bindings.disk_context(),
        tables: BTreeMap::new(),
        limits,
        config,
        depth: bindings
            .disk_context()
            .map_or(0, |context| context.depth + 1),
    };
    let disk = Bindings::Disk {
        bindings,
        context: &context,
    };
    crate::query::with_catalog(source.catalog(), &disk, limits, |bound| {
        crate::query::schema(statement, bound)?;
        run(&context, statement, bound)
    })
}
pub(crate) fn execute(
    source: &dyn DiskRead,
    statement: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    config: Config,
) -> Result<QueryResult> {
    let output = relation(source, statement, bindings, limits, config)?;
    let mut rows = Vec::new();
    let mut bytes = 0;
    for row in output.rows.iter()? {
        bindings.step(1)?;
        let row = row?;
        bindings
            .execution_limits()
            .check_rows(rows.len().saturating_add(1), "output")?;
        bindings.execution_limits().charge_bytes(
            &mut bytes,
            crate::query::batch::row_bytes(&row),
            "output",
        )?;
        rows.push(row);
    }
    Ok(QueryResult::Select {
        columns: output.columns,
        rows,
    })
}

/// Materialize lexical WITH definitions to disk, then run a mutation with the
/// same statement-start source and scalar/subquery bindings as a read query.
pub(crate) fn with_statement<T>(
    source: &dyn DiskRead,
    statement: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    config: Config,
    action: impl FnOnce(&Statement, &Bindings<'_>) -> Result<T>,
) -> Result<T> {
    params::preflight(statement, bindings)?;
    let context = Context {
        source,
        parent: None,
        tables: BTreeMap::new(),
        limits,
        config,
        depth: 0,
    };
    let disk = Bindings::Disk {
        bindings,
        context: &context,
    };
    crate::query::with_catalog(source.catalog(), &disk, limits, |bound| {
        with_body(&context, statement, bound, action)
    })
}
fn with_body<T>(
    context: &Context<'_>,
    statement: &Statement,
    bindings: &Bindings<'_>,
    action: impl FnOnce(&Statement, &Bindings<'_>) -> Result<T>,
) -> Result<T> {
    if let Statement::With { ctes, body } = statement {
        with_ctes(context, ctes, bindings, |child, bound| {
            with_body(child, body, bound, action)
        })
    } else {
        action(statement, bindings)
    }
}
fn with_ctes<T>(
    context: &Context<'_>,
    ctes: &[CommonTableExpr],
    bindings: &Bindings<'_>,
    action: impl FnOnce(&Context<'_>, &Bindings<'_>) -> Result<T>,
) -> Result<T> {
    let mut child = context.child()?;
    for cte in ctes {
        if cte.name.is_empty()
            || child
                .tables
                .insert(cte.name.to_ascii_lowercase(), None)
                .is_some()
        {
            return Err(Error::new("duplicate or empty CTE name"));
        }
    }
    // Bind every definition before scanning one, including unused definitions.
    for cte in ctes {
        let columns = {
            let bound = Bindings::Disk {
                bindings,
                context: &child,
            };
            crate::query::schema(&cte.query, &bound)?
        };
        child.tables.insert(
            cte.name.to_ascii_lowercase(),
            Some(Local {
                table: crate::query::materialized(cte, columns, Vec::new())?,
                rows: None,
            }),
        );
    }
    for cte in ctes {
        child.tables.insert(cte.name.to_ascii_lowercase(), None);
    }
    let mut count = 0u64;
    let mut bytes = 0u64;
    for cte in ctes {
        let output = {
            let bound = Bindings::Disk {
                bindings,
                context: &child,
            };
            run(&child, &cte.query, &bound)?
        };
        count = count.saturating_add(output.rows.len());
        for row in output.rows.iter()? {
            bindings.step(1)?;
            bytes = bytes.saturating_add(payload(&row?) as u64);
        }
        if count > context.limits.max_intermediate_rows as u64
            || bytes > context.limits.max_intermediate_bytes as u64
        {
            return Err(Error::new("CTE materialization limit exceeded"));
        }
        child.tables.insert(
            cte.name.to_ascii_lowercase(),
            Some(Local {
                table: crate::query::materialized(cte, output.columns, Vec::new())?,
                rows: Some(output.rows),
            }),
        );
    }
    let bound = Bindings::Disk {
        bindings,
        context: &child,
    };
    action(&child, &bound)
}
fn run(context: &Context<'_>, statement: &Statement, bindings: &Bindings<'_>) -> Result<DiskQuery> {
    bindings.step(1)?;
    match statement {
        Statement::Select(select) => select_rows(context, select, bindings),
        Statement::CompoundSelect(select) => compound(context, select, bindings),
        Statement::Derived(query) => {
            crate::query::with_outer(bindings, None, true, |bound| run(context, query, bound))
        }
        Statement::With { ctes, body } => with_ctes(context, ctes, bindings, |child, bound| {
            run(child, body, bound)
        }),
        _ => Err(Error::new("disk query requires a read statement")),
    }
}

type Names = Vec<(Rc<str>, Rc<str>)>;
fn ordinal(n: u64) -> Value {
    Value::Blob(n.to_be_bytes().to_vec())
}
fn source(
    context: &Context<'_>,
    select: &Select,
    bindings: &Bindings<'_>,
) -> Result<(Relation, Names)> {
    let Some(from) = &select.from else {
        let mut out = builder(context.config, bindings)?;
        out.push(&[])?;
        return Ok((out.finish()?, Vec::new()));
    };
    let table = context.table(&from.name)?;
    let mut names =
        crate::exec::column_names(from.alias.as_deref().unwrap_or(&from.name), &table.columns);
    let mut out = builder(context.config, bindings)?;
    let mut budget = crate::query_limits::QueryBudget::new(context.limits);
    let mut count = 0usize;
    let mut bytes = 0;
    let candidates = candidates(
        context,
        &from.name,
        from.alias.as_deref().unwrap_or(&from.name),
        select.where_clause.as_ref(),
        bindings,
    )?;
    let candidates = match candidates {
        Some(rows) => rows,
        None => context.scan(&from.name)?,
    };
    for row in candidates {
        bindings.step(1)?;
        let (_, row) = row?;
        budget.check_row_push(count)?;
        budget.charge_bytes(&mut bytes, payload(&row))?;
        count += 1;
        out.push(&row)?;
    }
    let mut rows = out.finish()?;
    for join in &from.joins {
        let right = context.table(&join.table)?;
        names.extend(crate::exec::column_names(
            join.alias.as_deref().unwrap_or(&join.table),
            &right.columns,
        ));
        let mut next = builder(context.config, bindings)?;
        count = 0;
        bytes = 0;
        for left in rows.iter()? {
            let left = left?;
            let mut matched = false;
            for row in context.scan(&join.table)? {
                bindings.step(1)?;
                budget.take_join_pair()?;
                let (_, right_row) = row?;
                let mut row = left.clone();
                row.extend(right_row);
                let scope = crate::exec::scope_from_row(&names, &row);
                if join
                    .on
                    .as_ref()
                    .map(|e| {
                        eval_expr_bound(e, &scope, None, bindings).and_then(|v| sql_truthy(&v))
                    })
                    .transpose()?
                    .unwrap_or(true)
                {
                    matched = true;
                    budget.check_row_push(count)?;
                    budget.charge_bytes(&mut bytes, payload(&row))?;
                    count += 1;
                    next.push(&row)?;
                }
            }
            if !matched && join.kind == JoinKind::Left {
                let mut row = left;
                row.resize(row.len() + right.columns.len(), Value::Null);
                budget.check_row_push(count)?;
                budget.charge_bytes(&mut bytes, payload(&row))?;
                count += 1;
                next.push(&row)?;
            }
        }
        rows = next.finish()?;
    }
    Ok((rows, names))
}

fn candidates<'a>(
    context: &'a Context<'_>,
    name: &str,
    label: &str,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
) -> Result<Option<RowScan<'a>>> {
    if context.local(name)?.is_some() {
        return Ok(None);
    }
    fn terms(
        expr: &Expr,
        label: &str,
        bindings: &Bindings<'_>,
        out: &mut Vec<(String, Value)>,
    ) -> Result<()> {
        let Expr::Binary { left, op, right } = expr else {
            return Ok(());
        };
        if *op == BinaryOp::And {
            terms(left, label, bindings, out)?;
            terms(right, label, bindings, out)?;
            return Ok(());
        }
        if *op != BinaryOp::Eq {
            return Ok(());
        }
        let column = |expr: &Expr| match expr {
            Expr::Column { table, name }
                if table.as_ref().is_none_or(|t| t.eq_ignore_ascii_case(label)) =>
            {
                Some(name.clone())
            }
            _ => None,
        };
        let constant = |expr: &Expr| match expr {
            Expr::Literal(v) => Ok(Some(v.clone())),
            Expr::Parameter(p) => bindings.get(p.slot).map(|v| Some(v.clone())),
            _ => Ok(None),
        };
        if let Some(name) = column(left) {
            if let Some(value) = constant(right)? {
                out.push((name, value));
            }
        } else if let Some(name) = column(right) {
            if let Some(value) = constant(left)? {
                out.push((name, value));
            }
        }
        Ok(())
    }
    let mut equalities = Vec::new();
    if let Some(predicate) = predicate {
        terms(predicate, label, bindings, &mut equalities)?;
    }
    for index in context.table(name)?.indexes.values() {
        let key = index
            .columns
            .iter()
            .map(|column| {
                equalities
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(column))
                    .map(|(_, value)| value.clone())
            })
            .collect::<Option<Row>>();
        if let Some(key) = key {
            if let Some(rows) = context.source.probe(name, &index.columns, &key)? {
                return Ok(Some(rows));
            }
        }
    }
    Ok(None)
}
fn payload(row: &[Value]) -> usize {
    row.iter()
        .fold(0usize, |sum, v| sum.saturating_add(v.payload_bytes()))
}

pub(crate) struct Group<'a> {
    rows: &'a Relation,
    names: &'a Names,
    config: Config,
}
impl Group<'_> {
    pub(crate) fn aggregate(
        &self,
        name: &str,
        args: &[Expr],
        distinct: bool,
        bindings: &Bindings<'_>,
    ) -> Result<Value> {
        if matches!(args, [Expr::Star]) {
            return Ok(Value::Integer(
                i64::try_from(self.rows.len()).map_err(|_| Error::new("COUNT overflow"))?,
            ));
        }
        let mut values = builder(self.config, bindings)?;
        for (index, row) in self.rows.iter()?.enumerate() {
            bindings.step(1)?;
            let scope = crate::exec::scope_from_row(self.names, &row?);
            let value = eval_expr_bound(&args[0], &scope, None, bindings)?;
            if !value.is_null() {
                values.push(&[value, ordinal(index as u64)])?;
            }
        }
        let mut values = values.finish()?;
        if distinct {
            values = values
                .sort_by(|a, b| a[0].cmp(&b[0]))?
                .dedup_sorted_by(|a, b| a[0].cmp(&b[0]))?
                .sort_by(|a, b| a[1].cmp(&b[1]))?;
        }
        let mut count = 0i64;
        let mut sum = Value::Integer(0);
        let mut real_sum = 0.0;
        let mut best: Option<Value> = None;
        for row in values.iter()? {
            bindings.step(1)?;
            let mut row = row?;
            let value = row.remove(0);
            count = count
                .checked_add(1)
                .ok_or_else(|| Error::new("COUNT overflow"))?;
            match name {
                "sum" => sum = crate::eval::add_values(&sum, &value)?,
                "avg" => {
                    real_sum += value
                        .as_f64()
                        .ok_or_else(|| Error::new("avg() requires numeric values"))?
                }
                "min" | "max" => {
                    if best.as_ref().is_none_or(|v| {
                        if name == "min" {
                            value < *v
                        } else {
                            value > *v
                        }
                    }) {
                        best = Some(value);
                    }
                }
                "count" => {}
                _ => return Err(Error::new("unknown aggregate")),
            }
        }
        Ok(match name {
            "count" => Value::Integer(count),
            "sum" if count > 0 => sum,
            "avg" if count > 0 => Value::Real(real_sum / count as f64),
            "min" | "max" => best.unwrap_or(Value::Null),
            _ => Value::Null,
        })
    }
}

fn select_rows(
    context: &Context<'_>,
    select: &Select,
    bindings: &Bindings<'_>,
) -> Result<DiskQuery> {
    let plan = crate::exec::plan_select(context.source.catalog(), select, bindings)?;
    let binding = crate::validate::source_scope(context.source.catalog(), &select.from, bindings)?;
    let (source, names) = source(context, select, bindings)?;
    let mut filtered = builder(context.config, bindings)?;
    for row in source.iter()? {
        bindings.step(1)?;
        let row = row?;
        let scope = crate::exec::scope_from_row(&names, &row);
        if select
            .where_clause
            .as_ref()
            .map(|e| eval_expr_bound(e, &scope, None, bindings).and_then(|v| sql_truthy(&v)))
            .transpose()?
            .unwrap_or(true)
        {
            filtered.push(&row)?;
        }
    }
    let filtered = filtered.finish()?;
    let mut output = builder(context.config, bindings)?;
    let mut sequence = 0u64;
    let mut emit = |scope: &Scope, bound: &Bindings<'_>| -> Result<()> {
        if let Some(having) = &select.having {
            if !sql_truthy(&eval_expr_bound(having, scope, None, bound)?)? {
                return Ok(());
            }
        }
        let mut values = Vec::with_capacity(plan.projections.len());
        for projection in &plan.projections {
            values.push(eval_expr_bound(&projection.expr, scope, None, bound)?);
        }
        // Evaluate ordering with this group's disk lease alive, but report its
        // error only after all projections and DISTINCT have finished.
        let keys = select
            .order_by
            .iter()
            .map(|order| {
                if let Expr::Column { table: None, name } = &order.expr {
                    if let Some(index) =
                        plan.names.iter().position(|n| n.eq_ignore_ascii_case(name))
                    {
                        return Ok(values[index].clone());
                    }
                }
                eval_expr_bound(&order.expr, scope, None, bound)
            })
            .collect::<Result<Row>>();
        let mut record = vec![ordinal(sequence)];
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| Error::new("result ordinal exhausted"))?;
        record.extend(values);
        match keys {
            Ok(keys) => {
                record.push(Value::Null);
                record.extend(keys);
            }
            Err(error) => {
                record.push(Value::Text(error.message));
                record.resize(record.len() + select.order_by.len(), Value::Null);
            }
        }
        output.push(&record)
    };
    if plan.aggregated {
        if select.group_by.is_empty() {
            let group = Group {
                rows: &filtered,
                names: &names,
                config: context.config,
            };
            let bound = Bindings::DiskGroup {
                bindings,
                group: &group,
            };
            let scope = filtered
                .iter()?
                .next()
                .transpose()?
                .map_or(binding.clone(), |r| crate::exec::scope_from_row(&names, &r));
            emit(&scope, &bound)?;
        } else {
            let key_count = select.group_by.len();
            let mut keyed = builder(context.config, bindings)?;
            for row in filtered.iter()? {
                let row = row?;
                let scope = crate::exec::scope_from_row(&names, &row);
                let mut item = select
                    .group_by
                    .iter()
                    .map(|e| eval_expr_bound(e, &scope, None, bindings))
                    .collect::<Result<Row>>()?;
                item.extend(row);
                keyed.push(&item)?;
            }
            let sorted = keyed
                .finish()?
                .sort_by(|a, b| a[..key_count].cmp(&b[..key_count]))?;
            let mut current_key: Option<Row> = None;
            let mut current = builder(context.config, bindings)?;
            for row in sorted.iter()? {
                bindings.step(1)?;
                let row = row?;
                let key = row[..key_count].to_vec();
                if current_key.as_ref().is_some_and(|old| *old != key) {
                    let group_rows = current.finish()?;
                    let group = Group {
                        rows: &group_rows,
                        names: &names,
                        config: context.config,
                    };
                    let bound = Bindings::DiskGroup {
                        bindings,
                        group: &group,
                    };
                    let rep = group_rows
                        .iter()?
                        .next()
                        .transpose()?
                        .expect("nonempty group");
                    emit(&crate::exec::scope_from_row(&names, &rep), &bound)?;
                    current = builder(context.config, bindings)?;
                }
                current_key = Some(key);
                current.push(&row[key_count..])?;
            }
            if current_key.is_some() {
                let group_rows = current.finish()?;
                let group = Group {
                    rows: &group_rows,
                    names: &names,
                    config: context.config,
                };
                let bound = Bindings::DiskGroup {
                    bindings,
                    group: &group,
                };
                let rep = group_rows
                    .iter()?
                    .next()
                    .transpose()?
                    .expect("nonempty group");
                emit(&crate::exec::scope_from_row(&names, &rep), &bound)?;
            }
        }
    } else {
        for row in filtered.iter()? {
            let row = row?;
            emit(&crate::exec::scope_from_row(&names, &row), bindings)?;
        }
    }
    drop(emit);
    let mut records = output.finish()?;
    let width = plan.names.len();
    if select.distinct {
        records = records
            .sort_by(|a, b| a[1..1 + width].cmp(&b[1..1 + width]))?
            .dedup_sorted_by(|a, b| a[1..1 + width].cmp(&b[1..1 + width]))?
            .sort_by(|a, b| a[0].cmp(&b[0]))?;
    }
    let offset = select
        .offset
        .as_ref()
        .map(|e| eval_const_int_bound(e, bindings))
        .transpose()?
        .unwrap_or(0);
    let limit = select
        .limit
        .as_ref()
        .map(|e| eval_const_int_bound(e, bindings))
        .transpose()?
        .unwrap_or(usize::MAX);
    for record in records.iter()? {
        let record = record?;
        if let Value::Text(message) = &record[width + 1] {
            return Err(Error::new(message.clone()));
        }
    }
    if !select.order_by.is_empty() {
        records = records.sort_by(|a, b| {
            for (index, order) in select.order_by.iter().enumerate() {
                let cmp = a[width + 2 + index].cmp(&b[width + 2 + index]);
                if cmp != Ordering::Equal {
                    return if order.desc { cmp.reverse() } else { cmp };
                }
            }
            Ordering::Equal
        })?;
    }
    let mut result = builder(context.config, bindings)?;
    for record in records.iter()?.skip(offset).take(limit) {
        bindings.step(1)?;
        let record = record?;
        result.push(&record[1..1 + width])?;
    }
    Ok(DiskQuery {
        columns: plan.names,
        rows: result.finish()?,
    })
}

fn compound(
    context: &Context<'_>,
    query: &CompoundSelect,
    bindings: &Bindings<'_>,
) -> Result<DiskQuery> {
    let offset = query
        .offset
        .as_ref()
        .map(|e| eval_const_int_bound(e, bindings))
        .transpose()?
        .unwrap_or(0);
    let limit = query
        .limit
        .as_ref()
        .map(|e| eval_const_int_bound(e, bindings))
        .transpose()?
        .unwrap_or(usize::MAX);
    let mut rows = empty(context.config, bindings)?;
    let mut columns = Vec::new();
    for (index, operand) in query.operands.iter().enumerate() {
        let branch = select_rows(context, operand, bindings)?;
        if index == 0 {
            columns = branch.columns;
        }
        let mut joined = builder(context.config, bindings)?;
        for row in rows.iter()?.chain(branch.rows.iter()?) {
            bindings.step(1)?;
            joined.push(&row?)?;
        }
        rows = joined.finish()?;
        if index > 0 && query.operators[index - 1] == CompoundOperator::Union {
            let mut keyed = builder(context.config, bindings)?;
            for (index, row) in rows.iter()?.enumerate() {
                let mut row = row?;
                row.insert(0, ordinal(index as u64));
                keyed.push(&row)?;
            }
            let unique = keyed
                .finish()?
                .sort_by(|a, b| a[1..].cmp(&b[1..]))?
                .dedup_sorted_by(|a, b| a[1..].cmp(&b[1..]))?
                .sort_by(|a, b| a[0].cmp(&b[0]))?;
            let mut result = builder(context.config, bindings)?;
            for row in unique.iter()? {
                result.push(&row?[1..])?;
            }
            rows = result.finish()?;
        }
        let mut count = 0usize;
        let mut bytes = 0usize;
        for row in rows.iter()? {
            bindings.step(1)?;
            let row = row?;
            count = count.saturating_add(1);
            bytes = bytes.saturating_add(payload(&row));
            if count > context.limits.max_intermediate_rows
                || bytes > context.limits.max_intermediate_bytes
            {
                return Err(Error::new("compound SELECT output limit exceeded"));
            }
        }
    }
    if !query.order_by.is_empty() {
        let ordering = query
            .order_by
            .iter()
            .map(|order| {
                let Expr::Column { table: None, name } = &order.expr else {
                    return Err(Error::new("compound ORDER BY requires output name"));
                };
                let position = columns
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::new("unknown compound ORDER BY column"))?;
                Ok((position, order.desc))
            })
            .collect::<Result<Vec<_>>>()?;
        rows = rows.sort_by(|a, b| {
            for &(position, desc) in &ordering {
                let cmp = a[position].cmp(&b[position]);
                if cmp != Ordering::Equal {
                    return if desc { cmp.reverse() } else { cmp };
                }
            }
            Ordering::Equal
        })?;
    }
    let mut result = builder(context.config, bindings)?;
    for row in rows.iter()?.skip(offset).take(limit) {
        bindings.step(1)?;
        result.push(&row?)?;
    }
    Ok(DiskQuery {
        columns,
        rows: result.finish()?,
    })
}
