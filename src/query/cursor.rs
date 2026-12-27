//! Bounded output cursor with fused terminal success/error and cancellation.
//! SQL supports one table, primitive scalar expressions, WHERE and constant
//! LIMIT/OFFSET. Joins, grouping, DISTINCT, ORDER BY, functions, allocating
//! casts/concatenation, and parameters are explicit unsupported errors.
//!
//! SQL binding/preflight scans borrowed source rows: all WHERE evaluations run
//! before projection validation, including LIMIT 0. Rows are then recomputed
//! lazily into batches, without collecting a legacy QueryResult. Source snapshot
//! storage, parser/binding metadata, and caller iterator internals are outside
//! execution-buffer accounting; output buffers and queues share one Budget.
use super::batch::row_bytes;
use super::bind::BoundExpr;
use super::{Batch, Budget, Reservation, MAX_BATCH_ROWS};
use crate::ast::{Expr, SelectItem, Statement};
use crate::catalog::Catalog;
use crate::{Error, Result, Row, Value};
use std::fmt;
use std::mem::size_of;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub struct CursorLimits {
    pub batch_rows: usize,
    pub batch_bytes: usize,
    pub max_query_bytes: usize,
}
impl Default for CursorLimits {
    fn default() -> Self {
        Self {
            batch_rows: MAX_BATCH_ROWS,
            batch_bytes: 1024 * 1024,
            max_query_bytes: 64 * 1024 * 1024,
        }
    }
}
impl CursorLimits {
    fn validate(self) -> Result<Self> {
        if self.batch_rows == 0 || self.batch_rows > MAX_BATCH_ROWS || self.batch_bytes == 0 {
            return Err(Error::new("invalid cursor batch limits"));
        }
        Ok(self)
    }
}
pub trait CatalogSource: Send + Sync {
    fn catalog(&self) -> &Catalog;
}
impl CatalogSource for Arc<Catalog> {
    fn catalog(&self) -> &Catalog {
        self
    }
}

type SourceRows = Box<dyn Iterator<Item = Result<(u64, Row)>> + Send>;

pub struct Cursor {
    rows: Option<SourceRows>,
    columns: Vec<String>,
    limits: CursorLimits,
    budget: Budget,
    pending: Option<(u64, Row, Reservation)>,
    error: Option<Error>,
    schema_version: u64,
}
impl fmt::Debug for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cursor")
            .field("columns", &self.columns)
            .field("schema_version", &self.schema_version)
            .finish_non_exhaustive()
    }
}
impl Cursor {
    pub fn from_rows<I>(rows: I, columns: Vec<String>, limits: CursorLimits) -> Result<Self>
    where
        I: Iterator<Item = Result<Row>> + Send + 'static,
    {
        let limits = limits.validate()?;
        let budget = Budget::new(limits.max_query_bytes);
        Ok(Self::new(
            rows.enumerate()
                .map(|(i, row)| row.map(|row| (i as u64, row))),
            columns,
            limits,
            budget,
            0,
        ))
    }
    fn new<I: Iterator<Item = Result<(u64, Row)>> + Send + 'static>(
        rows: I,
        columns: Vec<String>,
        limits: CursorLimits,
        budget: Budget,
        schema_version: u64,
    ) -> Self {
        Self {
            rows: Some(Box::new(rows)),
            columns,
            limits,
            budget,
            pending: None,
            error: None,
            schema_version,
        }
    }
    pub fn columns(&self) -> &[String] {
        &self.columns
    }
    pub(crate) fn set_schema_version(&mut self, schema_version: u64) {
        self.schema_version = schema_version;
    }
    pub fn schema_version(&self) -> u64 {
        self.schema_version
    }
    /// Configured bounds, also used by optional bounded batch schedulers.
    pub fn limits(&self) -> CursorLimits {
        self.limits
    }
    pub fn budget(&self) -> &Budget {
        &self.budget
    }
    pub fn cancel(&mut self) {
        self.rows = None;
        self.pending = None;
        self.error = None;
    }
    fn fail(&mut self, error: Error) -> Option<Result<Batch>> {
        self.cancel();
        Some(Err(error))
    }
    pub fn next_batch(&mut self) -> Result<Option<Batch>> {
        self.pull_batch().transpose()
    }
    fn pull_batch(&mut self) -> Option<Result<Batch>> {
        if let Some(error) = self.error.take() {
            return self.fail(error);
        }
        self.rows.as_ref()?;
        let mut rows = Vec::new();
        let mut ordinals = Vec::new();
        let mut staging = Vec::new();
        let mut bytes = self
            .columns
            .len()
            .saturating_mul(size_of::<super::Column>());
        while rows.len() < self.limits.batch_rows {
            let (ordinal, row, reservation) = if let Some(row) = self.pending.take() {
                row
            } else {
                match self.rows.as_mut().and_then(|rows| rows.next()) {
                    Some(Ok((ordinal, row))) => {
                        let reservation = match self.budget.reserve(row_bytes(&row) + 18) {
                            Ok(r) => r,
                            Err(e) => return self.fail(e),
                        };
                        (ordinal, row, reservation)
                    }
                    Some(Err(error)) => {
                        if rows.is_empty() {
                            return self.fail(error);
                        }
                        self.error = Some(error);
                        break;
                    }
                    None => {
                        self.rows = None;
                        break;
                    }
                }
            };
            if row.len() != self.columns.len() {
                return self.fail(Error::new("cursor row width mismatch"));
            }
            let next = bytes.saturating_add(row_bytes(&row) + 18);
            if next > self.limits.batch_bytes {
                if rows.is_empty() {
                    return self.fail(Error::new("batch byte limit exceeded"));
                }
                self.pending = Some((ordinal, row, reservation));
                break;
            }
            bytes = next;
            rows.push(row);
            ordinals.push(ordinal);
            staging.push(reservation);
        }
        if rows.is_empty() {
            return None;
        }
        // Batch's conservative reservation accounts for both staging and new
        // typed columns. Transfer the charge before column allocation begins.
        drop(staging);
        match Batch::from_rows(rows, ordinals, &self.budget, self.limits.batch_bytes) {
            Ok(batch) => Some(Ok(batch)),
            Err(e) => self.fail(e),
        }
    }
}
impl Iterator for Cursor {
    type Item = Result<Batch>;
    fn next(&mut self) -> Option<Self::Item> {
        self.pull_batch()
    }
}
impl std::iter::FusedIterator for Cursor {}

pub fn scan(
    catalog: Arc<Catalog>,
    sql: &str,
    limits: CursorLimits,
    schema_version: u64,
) -> Result<Cursor> {
    scan_source(catalog, sql, limits, schema_version)
}

pub fn scan_source(
    source: impl CatalogSource + 'static,
    sql: &str,
    limits: CursorLimits,
    schema_version: u64,
) -> Result<Cursor> {
    let limits = limits.validate()?;
    if sql.len() > limits.max_query_bytes {
        return Err(Error::new("streaming SQL input exceeds query budget"));
    }
    let statements = crate::parser::parse_statements(sql)?;
    let [Statement::Select(select)] = statements.as_slice() else {
        return Err(Error::new("streaming cursor requires one SELECT"));
    };
    if select.distinct
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
    {
        return Err(Error::new(
            "unsupported streaming SELECT shape; use the collecting API",
        ));
    }
    let from = select
        .from
        .as_ref()
        .ok_or_else(|| Error::new("unsupported streaming SELECT without a table"))?;
    if !from.joins.is_empty() {
        return Err(Error::new(
            "unsupported streaming joins; use the collecting API",
        ));
    }
    let table = source.catalog().get_table(&from.name)?;
    let label = crate::query::table_label(&from.name, &from.alias);
    let predicate = select
        .where_clause
        .as_ref()
        .map(|expr| BoundExpr::bind(expr, table, &label))
        .transpose()?;
    let mut projections = Vec::new();
    let mut columns = Vec::new();
    for item in &select.projections {
        match item {
            SelectItem::Star | SelectItem::QualifiedStar(_) => {
                if let SelectItem::QualifiedStar(qualifier) = item {
                    if !crate::eval::table_label_matches(&label, qualifier) {
                        return Err(Error::new(format!("no such table: {qualifier}")));
                    }
                }
                for (i, c) in table.columns.iter().enumerate() {
                    if !c.hidden {
                        projections.push(BoundExpr::Column(i));
                        columns.push(c.name.clone());
                    }
                }
            }
            SelectItem::Expr { expr, alias } => {
                projections.push(BoundExpr::bind(expr, table, &label)?);
                columns.push(alias.clone().unwrap_or_else(|| match expr {
                    Expr::Column { table: None, name } => name.clone(),
                    Expr::Column {
                        table: Some(t),
                        name,
                    } => format!("{t}.{name}"),
                    Expr::Literal(v) => v.to_display(),
                    _ => "expr".into(),
                }));
            }
        }
    }
    let constant = |expr: &Expr| -> Result<usize> {
        // Bind rejects functions/parameters/unknown columns before evaluating.
        let empty = crate::catalog::Table {
            name: String::new(),
            columns: vec![],
            rows: vec![],
            indexes: Default::default(),
        };
        BoundExpr::bind(expr, &empty, "")?;
        crate::eval::eval_const_int(expr)
    };
    let limit = select
        .limit
        .as_ref()
        .map(constant)
        .transpose()?
        .unwrap_or(usize::MAX);
    let offset = select
        .offset
        .as_ref()
        .map(constant)
        .transpose()?
        .unwrap_or(0);
    // Global WHERE phase is deliberately separate from projection phase. A
    // later-row predicate error therefore wins over an earlier-row projection
    // error, exactly as in the reference collecting engine.
    if let Some(predicate) = &predicate {
        for row in &table.rows {
            predicate.matches(row)?;
        }
    }
    for row in &table.rows {
        if predicate
            .as_ref()
            .map(|p| p.matches(row))
            .transpose()?
            .unwrap_or(true)
        {
            for expr in &projections {
                expr.evaluate(row)?;
            }
        }
    }
    let budget = Budget::new(limits.max_query_bytes);
    let rows = SqlRows {
        source: Arc::new(source),
        table: from.name.clone(),
        predicate,
        projections,
        index: 0,
        offset,
        remaining: limit,
        budget: budget.clone(),
        output: None,
    };
    Ok(Cursor::new(rows, columns, limits, budget, schema_version))
}

struct SqlRows {
    source: Arc<dyn CatalogSource>,
    table: String,
    predicate: Option<BoundExpr>,
    projections: Vec<BoundExpr>,
    index: usize,
    offset: usize,
    remaining: usize,
    budget: Budget,
    output: Option<Reservation>,
}
impl Iterator for SqlRows {
    type Item = Result<(u64, Row)>;
    fn next(&mut self) -> Option<Self::Item> {
        self.output = None;
        if self.remaining == 0 {
            return None;
        }
        loop {
            let table = match self.source.catalog().get_table(&self.table) {
                Ok(t) => t,
                Err(e) => return Some(Err(e)),
            };
            let ordinal = self.index;
            let row = table.rows.get(ordinal)?;
            self.index += 1;
            match self.predicate.as_ref().map(|p| p.matches(row)).transpose() {
                Ok(Some(false)) => continue,
                Err(e) => return Some(Err(e)),
                _ => {}
            }
            if self.offset > 0 {
                self.offset -= 1;
                continue;
            }
            let bytes = self.projections.iter().fold(
                size_of::<Row>() + self.projections.len() * size_of::<Value>(),
                |n, expr| n.saturating_add(expr.output_bytes(row)),
            );
            self.output = match self.budget.reserve(bytes) {
                Ok(reservation) => Some(reservation),
                Err(e) => return Some(Err(e)),
            };
            let result = self
                .projections
                .iter()
                .map(|expr| expr.evaluate(row).map(|value| value.into_owned()))
                .collect::<Result<Row>>();
            self.remaining -= 1;
            return Some(result.map(|row| (ordinal as u64, row)));
        }
    }
}
