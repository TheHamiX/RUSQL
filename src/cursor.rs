//! Owned snapshot cursors: simple SELECTs stream; other reads materialize within limits.

use std::iter::FusedIterator;
use std::rc::Rc;
use std::sync::Arc;

use crate::ast::{Expr, Statement};
use crate::catalog::Catalog;
use crate::eval::{eval_const_int_bound, eval_expr_bound, sql_truthy, Scope};
use crate::execution::ExecutionControl;
use crate::params::Bindings;
use crate::query_limits::QueryBudget;
use crate::{Error, PreparedStatement, QueryLimits, QueryResult, Result, Row, Value};

/// A read-only query over an owned catalog snapshot and owned parameter values.
/// Created by [`crate::MemoryDatabase`]; disk queries use [`crate::v2::disk::Cursor`].
///
/// Simple SELECTs without joins, grouping, DISTINCT, ORDER BY or subqueries
/// evaluate one source row at a time. Other read queries materialize within the
/// configured bounds when constructed; [`Self::is_streaming`] distinguishes them.
/// Schema and bindings are validated at construction, including empty sources.
/// Runtime errors are yielded once and fuse the iterator. Dropping a streaming
/// cursor stops its unfinished work. To observe errors in rows beyond a final
/// LIMIT/OFFSET, consume the cursor to exhaustion, just as for other lazy work.
/// Limits and cancellation are captured when the cursor is created.
///
/// ```
/// use rusql::{MemoryDatabase, Value};
/// let db = MemoryDatabase::new();
/// let cursor = db.query_params("SELECT ? AS n", &[Value::Integer(7)])?;
/// assert!(cursor.is_streaming());
/// assert_eq!(cursor.columns(), ["n"]);
/// assert_eq!(cursor.collect::<rusql::Result<Vec<_>>>()?, vec![vec![Value::Integer(7)]]);
/// # Ok::<(), rusql::Error>(())
/// ```
pub struct QueryCursor {
    columns: Vec<String>,
    values: Vec<Value>,
    control: ExecutionControl,
    mode: CursorMode,
    done: bool,
}

enum CursorMode {
    Streaming(Box<Stream>),
    Materialized(std::vec::IntoIter<Row>),
}

struct Stream {
    snapshot: Arc<Catalog>,
    table: Option<String>,
    names: Vec<(Rc<str>, Rc<str>)>,
    projections: Vec<Expr>,
    predicate: Option<Expr>,
    position: usize,
    source_count: usize,
    positions: Option<Vec<usize>>,
    source_bytes: usize,
    output_count: usize,
    output_bytes: usize,
    offset: usize,
    end: usize,
    budget: QueryBudget,
}

impl QueryCursor {
    pub(crate) fn new(
        snapshot: Arc<Catalog>,
        prepared: &PreparedStatement,
        values: Vec<Value>,
        limits: QueryLimits,
        control: ExecutionControl,
    ) -> Result<Self> {
        let positional = Bindings::positional(&prepared.inner.parameters, &values)?;
        let bindings = Bindings::Controlled {
            bindings: &positional,
            control: &control,
        };
        bindings.step(0)?;
        let statement = &prepared.inner.statement;
        crate::params::preflight(statement, &bindings)?;
        if !read_query(statement) {
            return Err(Error::new(
                "query cursors require a read-only SELECT statement",
            ));
        }
        if let Statement::Select(select) = statement {
            if !crate::query::contains_subquery(statement)
                && !select.distinct
                && select.group_by.is_empty()
                && select.having.is_none()
                && select.order_by.is_empty()
                && select
                    .from
                    .as_ref()
                    .is_none_or(|from| from.joins.is_empty())
            {
                let plan = crate::exec::plan_select(&snapshot, select, &bindings)?;
                if !plan.aggregated {
                    let columns = plan.names;
                    let projections = plan
                        .projections
                        .into_iter()
                        .map(|p| p.expr.into_owned())
                        .collect();
                    let offset = select
                        .offset
                        .as_ref()
                        .map(|e| eval_const_int_bound(e, &bindings))
                        .transpose()?
                        .unwrap_or(0);
                    let limit = select
                        .limit
                        .as_ref()
                        .map(|e| eval_const_int_bound(e, &bindings))
                        .transpose()?;
                    let (table, names, source_count, positions) = if let Some(from) = &select.from {
                        let table = snapshot.get_table(&from.name)?;
                        let positions = crate::exec::lookup_index(
                            table,
                            from.alias.as_deref().unwrap_or(&from.name),
                            &select.where_clause,
                            &bindings,
                        );
                        let count = positions.as_ref().map_or(table.rows.len(), Vec::len);
                        (
                            Some(from.name.clone()),
                            crate::exec::column_names(
                                from.alias.as_deref().unwrap_or(&from.name),
                                &table.columns,
                            ),
                            count,
                            positions,
                        )
                    } else {
                        (None, Vec::new(), 1, None)
                    };
                    let budget = QueryBudget::new(limits);
                    budget.check_rows(source_count)?;
                    let stream = Stream {
                        snapshot,
                        table,
                        names,
                        projections,
                        predicate: select.where_clause.clone(),
                        position: 0,
                        source_count,
                        positions,
                        source_bytes: 0,
                        output_count: 0,
                        output_bytes: 0,
                        offset,
                        end: limit.map_or(usize::MAX, |limit| offset.saturating_add(limit)),
                        budget,
                    };
                    return Ok(Self {
                        columns,
                        values,
                        control,
                        mode: CursorMode::Streaming(Box::new(stream)),
                        done: false,
                    });
                }
            }
        }
        let QueryResult::Select { columns, rows } =
            crate::query::execute(&snapshot, statement, &bindings, limits)?
        else {
            return Err(Error::new(
                "query cursors require a read-only SELECT statement",
            ));
        };
        Ok(Self {
            columns,
            values,
            control,
            mode: CursorMode::Materialized(rows.into_iter()),
            done: false,
        })
    }

    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Whether row evaluation is deferred until iteration, rather than materialized.
    pub fn is_streaming(&self) -> bool {
        matches!(self.mode, CursorMode::Streaming(_))
    }
}

impl Stream {
    fn next_row(&mut self, values: &[Value], control: &ExecutionControl) -> Result<Option<Row>> {
        let positional = Bindings::Positional(values);
        let bindings = Bindings::Controlled {
            bindings: &positional,
            control,
        };
        bindings.step(0)?;
        while self.position < self.source_count {
            bindings.step(1)?;
            let scope = if let Some(table) = &self.table {
                let table = self.snapshot.get_table(table)?;
                let index = self
                    .positions
                    .as_ref()
                    .map_or(self.position, |positions| positions[self.position]);
                let row = &table.rows[index];
                self.budget
                    .charge_bytes(&mut self.source_bytes, row_bytes(row))?;
                crate::exec::scope_from_row(&self.names, row)
            } else {
                Scope::default()
            };
            self.position += 1;
            if let Some(predicate) = &self.predicate {
                if !sql_truthy(&eval_expr_bound(predicate, &scope, None, &bindings)?)? {
                    continue;
                }
            }
            let mut row = Vec::with_capacity(self.projections.len());
            for expression in &self.projections {
                row.push(eval_expr_bound(expression, &scope, None, &bindings)?);
            }
            let index = self.output_count;
            self.output_count = self.output_count.saturating_add(1);
            control.limits.check_rows(self.output_count, "output")?;
            control
                .limits
                .charge_bytes(&mut self.output_bytes, row_bytes(&row), "output")?;
            if index >= self.offset && index < self.end {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

impl Iterator for QueryCursor {
    type Item = Result<Row>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let result = match &mut self.mode {
            CursorMode::Streaming(stream) => stream.next_row(&self.values, &self.control),
            CursorMode::Materialized(rows) => self.control.step(0).map(|_| rows.next()),
        };
        match result {
            Ok(Some(row)) => Some(Ok(row)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}
impl FusedIterator for QueryCursor {}

fn read_query(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_)
        | Statement::CompoundSelect(_)
        | Statement::Values { .. }
        | Statement::Pragma { .. } => true,
        Statement::Derived(query) => read_query(query),
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            ctes.iter().all(|cte| read_query(&cte.query)) && read_query(body)
        }
        _ => false,
    }
}
fn row_bytes(row: &Row) -> usize {
    row.iter()
        .fold(0usize, |sum, v| sum.saturating_add(v.payload_bytes()))
}
