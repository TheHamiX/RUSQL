//! Full read dialect over schema-only catalogs and restartable disk row scans.
//! Small intermediate relations use bounded buffers and spill on overflow.
use super::plan::{self, AccessPlan};
use super::spill::{
    buffered::{Relation, RelationBuilder},
    Config,
};
use crate::ast::{
    BinaryOp, Collation, CommonTableExpr, CompoundOperator, CompoundSelect, Expr, JoinKind, Select,
    Statement,
};
use crate::catalog::{Catalog, Table};
use crate::eval::{eval_const_int_bound, eval_expr_bound, sql_truthy, Scope};
use crate::params::{self, Bindings};
use crate::{Error, QueryLimits, QueryResult, Result, Row, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// A read-only inspection shares work and cancellation limits with the query.
pub struct Inspection<'a> {
    pub(crate) bindings: &'a Bindings<'a>,
    pub quick: bool,
}
impl Inspection<'_> {
    pub fn step(&self, work: u64) -> Result<()> {
        self.bindings.step(work)
    }
}

/// The catalog supplies descriptors only. Scans must retain their immutable
/// statement snapshot, use stable row order, and decode rows incrementally.
pub type RowScan<'a> = Box<dyn Iterator<Item = Result<(u64, Row)>> + 'a>;
/// An index-only candidate stream and a lookup on the same pinned table.
/// All probes for the table use the same stable identifier namespace.
pub struct IndexHits<'a> {
    pub ids: Box<dyn Iterator<Item = Result<u64>> + 'a>,
    pub fetch: Box<dyn Fn(u64) -> Result<Row> + 'a>,
}

/// Internal identifiers and on-disk lengths of live rows in scan order.
pub type RowSizes<'a> = Box<dyn Iterator<Item = Result<(u64, usize)>> + 'a>;
/// Number of index entries decoded into one batch for index-only scans.
pub const INDEX_BATCH_ROWS: usize = 64;
/// One index entry decoded without reading its table row. `values` are the
/// exact index key components in index key order.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexEntry {
    pub id: u64,
    pub values: Vec<Value>,
}
/// Batched index entries in stable source order.
pub type IndexBatches<'a> = Box<dyn Iterator<Item = Result<Vec<IndexEntry>>> + 'a>;
/// Index-only scan request: equality on the leading `prefix` key components,
/// optionally followed by bounds on the component at `range_offset`.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexScan {
    pub position: usize,
    pub prefix: Vec<Value>,
    pub range_offset: Option<usize>,
    pub lower: Option<(Value, bool)>,
    pub upper: Option<(Value, bool)>,
}
pub trait DiskRead {
    fn catalog(&self) -> &Catalog;
    fn scan(&self, table: &str) -> Result<RowScan<'_>>;
    /// Oldest commit sequence pinned by any live snapshot in this store.
    fn oldest_pinned_commit_seq(&self) -> Option<u64> {
        None
    }
    /// Active write transactions/connections in this store.
    fn active_writers(&self) -> usize {
        0
    }
    /// Live resource accounting for this read source.
    fn resource_stats(&self) -> super::resources::ResourceStats {
        super::resources::ResourceStats::default()
    }
    /// Optional range read in integer primary-key order. The two bounds are
    /// (value, inclusive). When key_only is true, the caller will only use the
    /// primary-key column. The other positions may contain NULL placeholders.
    fn ordered_primary(
        &self,
        _table: &str,
        _lower: Option<(i64, bool)>,
        _upper: Option<(i64, bool)>,
        _descending: bool,
        _key_only: bool,
    ) -> Result<Option<RowScan<'_>>> {
        Ok(None)
    }
    /// Optional key-only scan. A row of width N must have at most the returned
    /// length plus 8*N bytes of SQL value payload.
    fn row_sizes(&self, _table: &str) -> Result<Option<RowSizes<'_>>> {
        Ok(None)
    }
    /// Validate accessible table records. Persistent sources also check their
    /// own physical index entries when a full inspection is requested.
    fn check_integrity(&self, inspection: &Inspection<'_>) -> Result<()> {
        for (name, table) in &self.catalog().tables {
            table.validate_schema()?;
            for row in self.scan(name)? {
                inspection.step(1)?;
                table.validate_row(&row?.1)?;
            }
        }
        Ok(())
    }
    /// Exact membership in an unconditional index at a known ordinal.
    /// The key is normalized using the indexed collations. Return None if
    /// the key is lossy or if the source cannot prove membership directly.
    fn index_contains(
        &self,
        _table: &str,
        _position: usize,
        _key: &[Value],
    ) -> Result<Option<bool>> {
        Ok(None)
    }
    /// Optional equality candidate scan on a leading column prefix of an
    /// index, in stable source order. Implementations must return a superset
    /// of matches under Value's SQL equality; predicates are rechecked by the
    /// executor. None requests the ordinary full scan.
    fn probe(
        &self,
        _table: &str,
        _columns: &[String],
        _key: &[Value],
    ) -> Result<Option<RowScan<'_>>> {
        Ok(None)
    }
    /// Optional range candidate scan: equality on the leading `columns`
    /// prefix (with `key` values), then `lower`/`upper` bounds on the next
    /// index column. Bounds are `(value, inclusive)`. None requests a scan.
    fn range_probe(
        &self,
        _table: &str,
        _columns: &[String],
        _key: &[Value],
        _range_column: &str,
        _lower: Option<&(Value, bool)>,
        _upper: Option<&(Value, bool)>,
    ) -> Result<Option<RowScan<'_>>> {
        Ok(None)
    }
    /// Probe the precise index ordinal selected from the statement catalog.
    /// Implementations with a single access path per column can use the default.
    fn planned_probe(
        &self,
        _position: Option<usize>,
        table: &str,
        columns: &[String],
        key: &[Value],
    ) -> Result<Option<RowScan<'_>>> {
        self.probe(table, columns, key)
    }
    /// Range counterpart of planned_probe. None denotes an unplanned request.
    #[allow(clippy::too_many_arguments)]
    fn planned_range_probe(
        &self,
        _position: Option<usize>,
        table: &str,
        columns: &[String],
        key: &[Value],
        range_column: &str,
        lower: Option<&(Value, bool)>,
        upper: Option<&(Value, bool)>,
    ) -> Result<Option<RowScan<'_>>> {
        self.range_probe(table, columns, key, range_column, lower, upper)
    }
    /// Optional covering equality probe: the same rows as `probe`, built only
    /// from index key entries when the index covers the needed columns.
    fn covering_probe(
        &self,
        _table: &str,
        _columns: &[String],
        _required: &[String],
        _key: &[Value],
    ) -> Result<Option<RowScan<'_>>> {
        Ok(None)
    }
    /// Optional late materialization for OR and IN. The ordinal and normalized
    /// prefix come from the current catalog. Bounds constrain the next key.
    fn index_hits(
        &self,
        _table: &str,
        _position: usize,
        _key: &[Value],
        _lower: Option<&(Value, bool)>,
        _upper: Option<&(Value, bool)>,
    ) -> Result<Option<IndexHits<'_>>> {
        Ok(None)
    }
    /// Optional covering range probe, built without reading table rows.
    #[allow(clippy::too_many_arguments)]
    fn covering_range_probe(
        &self,
        _table: &str,
        _columns: &[String],
        _required: &[String],
        _key: &[Value],
        _range_column: &str,
        _lower: Option<&(Value, bool)>,
        _upper: Option<&(Value, bool)>,
    ) -> Result<Option<RowScan<'_>>> {
        Ok(None)
    }
    /// Whether this source can answer an index-only scan with batched index
    /// entries and without reading table rows.
    fn index_only_supported(&self, _table: &str, _scan: &IndexScan) -> Result<bool> {
        Ok(false)
    }
    /// Batched index entries for an index-only scan. A source that reported
    /// support for the same request must return `Some`.
    fn index_only_batches(
        &self,
        _table: &str,
        _scan: &IndexScan,
    ) -> Result<Option<IndexBatches<'_>>> {
        Ok(None)
    }
}

/// Run a planner access path against a disk read source, falling back to a
/// full scan when the source does not implement that index probe.
pub(crate) fn access_rows<'a>(
    source: &'a dyn DiskRead,
    table: &str,
    plan: &AccessPlan,
    bindings: &Bindings<'_>,
    config: Config,
) -> Result<RowScan<'a>> {
    match plan {
        AccessPlan::Scan => source.scan(table),
        AccessPlan::Probe {
            position,
            columns,
            key,
        } => match source.planned_probe(Some(*position), table, columns, key)? {
            Some(rows) => Ok(rows),
            None => source.scan(table),
        },
        AccessPlan::Range {
            position,
            columns,
            key,
            range_column,
            lower,
            upper,
        } => match source.planned_range_probe(
            Some(*position),
            table,
            columns,
            key,
            range_column,
            lower.as_ref(),
            upper.as_ref(),
        )? {
            Some(rows) => Ok(rows),
            None => source.scan(table),
        },
        AccessPlan::Union { branches } => {
            // Keep only sorted row ids for native disk sources. Other DiskRead
            // implementations may supply full rows; those also spill under the
            // configured run budget instead of growing a result-sized map.
            let mut fetch = None;
            let mut merged = builder(config, bindings)?;
            for (i, branch) in branches.iter().enumerate() {
                let (position, key, lower, upper) = match branch {
                    AccessPlan::Probe { position, key, .. } => (*position, key, None, None),
                    AccessPlan::Range {
                        position,
                        key,
                        lower,
                        upper,
                        ..
                    } => (*position, key, lower.as_ref(), upper.as_ref()),
                    _ => return source.scan(table),
                };
                if i == 0 || fetch.is_some() {
                    if let Some(hits) = source.index_hits(table, position, key, lower, upper)? {
                        fetch.get_or_insert(hits.fetch);
                        for id in hits.ids {
                            bindings.step(1)?;
                            merged.push(&[ordinal(id?)])?;
                        }
                        continue;
                    }
                    if fetch.is_some() {
                        return source.scan(table);
                    }
                }
                let rows = match branch {
                    AccessPlan::Probe { columns, .. } => {
                        source.planned_probe(Some(position), table, columns, key)?
                    }
                    AccessPlan::Range {
                        columns,
                        range_column,
                        ..
                    } => source.planned_range_probe(
                        Some(position),
                        table,
                        columns,
                        key,
                        range_column,
                        lower,
                        upper,
                    )?,
                    _ => unreachable!(),
                };
                let Some(rows) = rows else {
                    return source.scan(table);
                };
                for row in rows {
                    bindings.step(1)?;
                    let (id, mut row) = row?;
                    row.insert(0, ordinal(id));
                    merged.push(&row)?;
                }
            }
            let by_id = |a: &Row, b: &Row| a[0].cmp(&b[0]);
            let ids = merged.finish()?.sort_by(by_id)?.dedup_sorted_by(by_id)?;
            Ok(Box::new(ids.iter()?.map(move |item| {
                let mut item = item?;
                let Some(Value::Blob(bytes)) = item.first() else {
                    return Err(Error::new("invalid index union identity"));
                };
                let id = u64::from_be_bytes(
                    bytes
                        .as_slice()
                        .try_into()
                        .map_err(|_| Error::new("invalid index union identity"))?,
                );
                let row = if let Some(fetch) = &fetch {
                    fetch(id)?
                } else {
                    item.remove(0);
                    item
                };
                Ok((id, row))
            })))
        }
    }
}

/// A completed disk relation. Iteration and clones retain its scratch files.
pub struct DiskQuery {
    pub columns: Vec<String>,
    pub rows: super::spill::Relation,
}

pub(crate) struct Output {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Relation,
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
    let output = relation(source, &prepared.inner.statement, &bindings, limits, config)?;
    Ok(DiskQuery {
        columns: output.columns,
        rows: output.rows.into_file(config)?,
    })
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
    /// Keep EXPLAIN and execution on the same physical path. Constructing
    /// a cursor only pins the snapshot, without fetching result rows.
    pub(crate) fn primary_page(
        &self,
        select: &Select,
        plan: &crate::exec::SelectPlan<'_>,
        bindings: &Bindings<'_>,
    ) -> Result<Option<(plan::PrimaryPage, RowScan<'_>)>> {
        let Some(from) = &select.from else {
            return Ok(None);
        };
        if from.arguments.is_some() || self.local(&from.name)?.is_some() {
            return Ok(None);
        }
        let Some(page) = plan::primary_page(self.table(&from.name)?, select, plan, bindings) else {
            return Ok(None);
        };
        let scan = self.source.ordered_primary(
            &from.name,
            page.lower,
            page.upper,
            page.descending,
            page.key_only,
        )?;
        Ok(scan.map(|rows| (page, rows)))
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
    fn source_table(&self, name: &str, arguments: Option<&[Expr]>) -> Result<&Table> {
        match arguments {
            Some(args) => Ok(crate::json::table::schema(name, args)?),
            None => self.table(name),
        }
    }
    pub(crate) fn select_into_temp(
        &self,
        query: &Statement,
        b: &Bindings<'_>,
    ) -> Result<QueryResult> {
        execute(self.source, query, b, self.limits, self.config)
    }
    pub(crate) fn temp_update_source(
        &self,
        from: &crate::ast::TableRef,
        b: &Bindings<'_>,
    ) -> Result<UpdateSource> {
        let (layout, rows) = from_rows(self.source, from, b, self.limits, self.config)?;
        let names = layout
            .into_iter()
            .map(|(table, column, collation)| (Rc::from(table), Rc::from(column), collation))
            .collect();
        Ok(UpdateSource { names, rows })
    }
    pub(crate) fn local_table(&self, name: &str) -> Result<Option<&Table>> {
        Ok(self.local(name)?.map(|local| &local.table))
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
) -> Result<Output> {
    relation_prefix(source, statement, bindings, limits, config, None)
}

/// Only the outer result may be shortened. All inner sources, compound
/// operands and aggregate inputs must retain their full SQL semantics.
pub(crate) fn relation_prefix(
    source: &dyn DiskRead,
    statement: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    config: Config,
    prefix: Option<usize>,
) -> Result<Output> {
    if !crate::query::is_read(statement) {
        return Err(Error::new("disk query requires a read statement"));
    }
    params::preflight(statement, bindings)?;
    let expanded = crate::query::expand_views(source.catalog(), statement)?;
    let statement = &expanded;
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
        run_prefix(&context, statement, bound, prefix)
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

/// Restart the source for each target row without retaining it in RAM.
pub(crate) struct UpdateSource {
    names: Names,
    rows: Relation,
}
impl UpdateSource {
    pub(crate) fn scopes(&self) -> Result<impl Iterator<Item = Result<Scope>> + '_> {
        Ok(self
            .rows
            .iter()?
            .map(|item| Ok(crate::exec::scope_from_row(&self.names, &item?))))
    }
}

/// Source column labels (table, column, collation) and the spilled relation.
type SourceRows = (Vec<(String, String, Collation)>, Relation);

/// Build the joined source rows of an UPDATE ... FROM clause against one
/// statement snapshot, returning column labels and a spilled relation.
pub(crate) fn from_rows(
    read: &dyn DiskRead,
    from: &crate::ast::TableRef,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
    config: Config,
) -> Result<SourceRows> {
    let context = Context {
        source: read,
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
    crate::query::with_catalog(read.catalog(), &disk, limits, |bound| {
        let select = Select {
            distinct: false,
            projections: vec![crate::ast::SelectItem::Star],
            from: Some(from.clone()),
            where_clause: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
        };
        crate::query::schema(&Statement::Select(Box::new(select.clone())), bound)?;
        let (rows, names) = source(&context, &select, bound, None)?;
        let layout = names
            .iter()
            .map(|(table, column, collation)| (table.to_string(), column.to_string(), *collation))
            .collect();
        Ok((layout, rows))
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
    let expanded = crate::query::expand_views(source.catalog(), statement)?;
    let statement = &expanded;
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
    if let Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } = statement {
        let recursive = matches!(statement, Statement::WithRecursive { .. });
        with_ctes(context, ctes, recursive, bindings, |child, bound| {
            with_body(child, body, bound, action)
        })
    } else {
        action(statement, bindings)
    }
}
fn with_ctes<T>(
    context: &Context<'_>,
    ctes: &[CommonTableExpr],
    recursive: bool,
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
        let columns = if recursive && crate::query::references_table(&cte.query, &cte.name) {
            let columns = recursive_base_columns(&child, cte, bindings)?;
            child.tables.insert(
                cte.name.to_ascii_lowercase(),
                Some(Local {
                    table: crate::query::materialized(cte, columns.clone(), Vec::new())?,
                    rows: None,
                }),
            );
            let bound = Bindings::Disk {
                bindings,
                context: &child,
            };
            crate::query::schema(&cte.query, &bound)?;
            columns
        } else {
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
        if recursive && crate::query::references_table(&cte.query, &cte.name) {
            materialize_recursive(&mut child, cte, bindings, &mut count, &mut bytes)?;
            continue;
        }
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
    crate::query::validate_recursive_query(query)?;
    let bound = Bindings::Disk {
        bindings,
        context: child,
    };
    crate::query::schema(
        &Statement::Select(Box::new(query.operands[0].clone())),
        &bound,
    )
}

/// Iterate a recursive CTE on disk relations. Only one working set and one row
/// buffer are resident; accumulated rows stay in scratch files.
fn materialize_recursive(
    child: &mut Context<'_>,
    cte: &CommonTableExpr,
    bindings: &Bindings<'_>,
    count: &mut u64,
    bytes: &mut u64,
) -> Result<()> {
    let Statement::CompoundSelect(query) = cte.query.as_ref() else {
        unreachable!("recursive query validated above")
    };
    let base = {
        let bound = Bindings::Disk {
            bindings,
            context: &*child,
        };
        run(
            &*child,
            &Statement::Select(Box::new(query.operands[0].clone())),
            &bound,
        )?
    };
    let columns = base.columns;
    let width = columns.len();
    let mut all = base.rows;
    for row in all.iter()? {
        bindings.step(1)?;
        *count = count.saturating_add(1);
        *bytes = bytes.saturating_add(payload(&row?) as u64);
    }
    check_cte_limits(child, *count, *bytes)?;
    let distinct = query.operators.contains(&CompoundOperator::Union);
    let mut seen: Option<Relation> = if distinct { Some(all.clone()) } else { None };
    let mut working = all.clone();
    let mut rounds = 0usize;
    while !working.is_empty() {
        rounds += 1;
        if rounds > 1000 {
            return Err(Error::new("recursive CTE exceeded iteration limit of 1000"));
        }
        child.tables.insert(
            cte.name.to_ascii_lowercase(),
            Some(Local {
                table: crate::query::materialized(cte, columns.clone(), Vec::new())?,
                rows: Some(working.clone()),
            }),
        );
        let mut raw = builder(child.config, bindings)?;
        for operand in query.operands.iter().skip(1) {
            let output = {
                let bound = Bindings::Disk {
                    bindings,
                    context: &*child,
                };
                run(
                    &*child,
                    &Statement::Select(Box::new(operand.clone())),
                    &bound,
                )?
            };
            if output.columns.len() != width {
                return Err(Error::new(
                    "compound SELECT operands have unequal output width",
                ));
            }
            for row in output.rows.iter()? {
                bindings.step(1)?;
                raw.push(&row?)?;
            }
        }
        let candidates = raw.finish()?;
        let next = if distinct {
            let sorted = candidates
                .sort_by(|a, b| a.cmp(b))?
                .dedup_sorted_by(|a, b| a.cmp(b))?;
            let prior = seen
                .as_ref()
                .expect("seen set exists")
                .clone()
                .sort_by(|a, b| a.cmp(b))?;
            let fresh = relation_difference(child.config, bindings, &sorted, &prior)?;
            let mut extended = builder(child.config, bindings)?;
            for row in seen
                .as_ref()
                .expect("seen set exists")
                .iter()?
                .chain(fresh.iter()?)
            {
                bindings.step(1)?;
                extended.push(&row?)?;
            }
            seen = Some(extended.finish()?);
            fresh
        } else {
            candidates
        };
        if next.is_empty() {
            break;
        }
        for row in next.iter()? {
            bindings.step(1)?;
            *count = count.saturating_add(1);
            *bytes = bytes.saturating_add(payload(&row?) as u64);
        }
        check_cte_limits(child, *count, *bytes)?;
        let mut extended = builder(child.config, bindings)?;
        for row in all.iter()?.chain(next.iter()?) {
            bindings.step(1)?;
            extended.push(&row?)?;
        }
        all = extended.finish()?;
        working = next;
    }
    child.tables.insert(
        cte.name.to_ascii_lowercase(),
        Some(Local {
            table: crate::query::materialized(cte, columns, Vec::new())?,
            rows: Some(all),
        }),
    );
    Ok(())
}

fn check_cte_limits(child: &Context<'_>, count: u64, bytes: u64) -> Result<()> {
    if count > child.limits.max_intermediate_rows as u64
        || bytes > child.limits.max_intermediate_bytes as u64
    {
        return Err(Error::new("CTE materialization limit exceeded"));
    }
    Ok(())
}

/// Rows present in sorted `left` and absent from sorted `right`.
fn relation_difference(
    config: Config,
    bindings: &Bindings<'_>,
    left: &Relation,
    right: &Relation,
) -> Result<Relation> {
    let mut out = builder(config, bindings)?;
    let mut prior = right.iter()?.peekable();
    for row in left.iter()? {
        bindings.step(1)?;
        let row = row?;
        let mut present = false;
        loop {
            let ordering = match prior.peek() {
                None => break,
                Some(Err(_)) => return Err(prior.next().expect("peeked").unwrap_err()),
                Some(Ok(candidate)) => candidate.as_slice().cmp(row.as_slice()),
            };
            match ordering {
                Ordering::Less => {
                    prior.next();
                }
                Ordering::Equal => {
                    present = true;
                    break;
                }
                Ordering::Greater => break,
            }
        }
        if !present {
            out.push(&row)?;
        }
    }
    out.finish()
}
fn run(context: &Context<'_>, statement: &Statement, bindings: &Bindings<'_>) -> Result<Output> {
    run_prefix(context, statement, bindings, None)
}
fn run_prefix(
    context: &Context<'_>,
    statement: &Statement,
    bindings: &Bindings<'_>,
    prefix: Option<usize>,
) -> Result<Output> {
    bindings.step(1)?;
    match statement {
        Statement::Select(select) => select_rows(context, select, bindings, prefix),
        Statement::CompoundSelect(select) => compound(context, select, bindings),
        Statement::Values {
            rows,
            order_by,
            limit,
            offset,
        } => values_rows(context, rows, order_by, limit, offset, bindings),
        Statement::Pragma { name, argument } => {
            if matches!(name.as_str(), "integrity_check" | "quick_check") {
                context.source.check_integrity(&Inspection {
                    bindings,
                    quick: name == "quick_check",
                })?;
            }
            if name == "active_writers" {
                let columns = crate::pragma::schema(name, argument.as_ref())?;
                let rows = vec![vec![Value::Integer(
                    context.source.active_writers().min(i64::MAX as usize) as i64,
                )]];
                let mut out = builder(context.config, bindings)?;
                for row in &rows {
                    bindings.step(1)?;
                    out.push(row)?;
                }
                return Ok(Output {
                    columns,
                    rows: out.finish()?,
                });
            }
            if crate::pragma::is_oldest_pinned_commit_seq(name) {
                let columns = crate::pragma::schema(name, argument.as_ref())?;
                let rows = if let Some(sequence) = context.source.oldest_pinned_commit_seq() {
                    vec![vec![Value::Integer(
                        sequence.min(i64::MAX as u64) as i64
                    )]]
                } else {
                    vec![vec![Value::Null]]
                };
                let mut out = builder(context.config, bindings)?;
                for row in &rows {
                    bindings.step(1)?;
                    out.push(row)?;
                }
                return Ok(Output {
                    columns,
                    rows: out.finish()?,
                });
            }
            if name == "resource_stats" {
                let columns = crate::pragma::schema(name, argument.as_ref())?;
                let stats = context.source.resource_stats();
                let mut out = builder(context.config, bindings)?;
                bindings.step(1)?;
                out.push(&stats.pragma_values())?;
                return Ok(Output {
                    columns,
                    rows: out.finish()?,
                });
            }
            if name == "foreign_key_check" {
                let columns = crate::pragma::schema(name, argument.as_ref())?;
                let mut out = builder(context.config, bindings)?;
                crate::constraints::foreign::check(
                    context.source.catalog(),
                    argument.as_ref(),
                    Some(context.source),
                    bindings,
                    |row| out.push(&row),
                )?;
                return Ok(Output {
                    columns,
                    rows: out.finish()?,
                });
            }
            let (columns, rows) = crate::pragma::rows(
                context.source.catalog(),
                name,
                argument.as_ref(),
                bindings.pragma_settings(),
            )?;
            let mut out = builder(context.config, bindings)?;
            for row in &rows {
                bindings.step(1)?;
                out.push(row)?;
            }
            Ok(Output {
                columns,
                rows: out.finish()?,
            })
        }
        Statement::Derived(query) => {
            crate::query::with_outer(bindings, None, true, |bound| run(context, query, bound))
        }
        Statement::Explain {
            query_plan,
            statement,
        } => {
            let mut actual = None;
            if *query_plan
                && !matches!(statement.as_ref(), Statement::Explain { .. })
                && crate::query::is_read(statement)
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
                let (executed, trace) = plan::with_actual_trace(|| {
                    relation_prefix(
                        context.source,
                        statement,
                        &trace_bindings,
                        context.limits,
                        context.config,
                        None,
                    )
                });
                if let Ok(output) = executed {
                    let total_rows = output.rows.len();
                    drop(output);
                    actual = Some(crate::explain::ExplainActual {
                        total_rows,
                        plan_rows: trace,
                    });
                }
            }
            let QueryResult::Select { columns, rows } = crate::explain::explain(
                context.source.catalog(),
                statement,
                *query_plan,
                bindings,
                prefix.is_some(),
                actual.as_ref(),
            )?
            else {
                unreachable!("EXPLAIN returns rows")
            };
            let mut out = builder(context.config, bindings)?;
            for row in &rows {
                bindings.step(1)?;
                out.push(row)?;
            }
            Ok(Output {
                columns,
                rows: out.finish()?,
            })
        }
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            let recursive = matches!(statement, Statement::WithRecursive { .. });
            with_ctes(context, ctes, recursive, bindings, |child, bound| {
                run_prefix(child, body, bound, prefix)
            })
        }
        _ => Err(Error::new("disk query requires a read statement")),
    }
}

type Names = Vec<(Rc<str>, Rc<str>, Collation)>;
fn ordinal(n: u64) -> Value {
    Value::Blob(n.to_be_bytes().to_vec())
}

fn values_rows(
    context: &Context<'_>,
    values: &[Vec<Expr>],
    order_by: &[crate::ast::OrderBy],
    limit: &Option<Expr>,
    offset: &Option<Expr>,
    bindings: &Bindings<'_>,
) -> Result<Output> {
    let columns = crate::exec::values_schema(values, bindings)?;
    let names: Names = columns
        .iter()
        .map(|name| (Rc::from(""), Rc::from(name.as_str()), Collation::Binary))
        .collect();
    let scope = Scope {
        entries: names
            .iter()
            .map(|(t, c, collation)| (t.clone(), c.clone(), Value::Null, *collation))
            .collect(),
    };
    let mut resolved = Vec::with_capacity(order_by.len());
    for order in order_by {
        crate::validate::expression(&order.expr, &scope, false, bindings)?;
        let expr = match &order.expr {
            Expr::Literal(Value::Integer(k)) => {
                if *k < 1 || *k as usize > columns.len() {
                    return Err(Error::new(format!(
                        "ORDER BY term out of range - should be between 1 and {}",
                        columns.len()
                    )));
                }
                Expr::Column {
                    table: None,
                    name: columns[*k as usize - 1].clone(),
                }
            }
            other => other.clone(),
        };
        resolved.push(crate::ast::OrderBy {
            expr,
            desc: order.desc,
        });
    }
    let offset = offset
        .as_ref()
        .map(|e| eval_const_int_bound(e, bindings))
        .transpose()?
        .unwrap_or(0);
    let limit = limit
        .as_ref()
        .map(|e| eval_const_int_bound(e, bindings))
        .transpose()?
        .unwrap_or(usize::MAX);
    let empty = Scope::default();
    let mut rows: Vec<(Row, Row)> = Vec::with_capacity(values.len());
    for row in values {
        bindings.step(1)?;
        let mut out = Vec::with_capacity(row.len());
        for expr in row {
            out.push(eval_expr_bound(expr, &empty, None, bindings)?);
        }
        let row_scope = crate::exec::scope_from_row(&names, &out);
        let mut keys = Vec::with_capacity(resolved.len());
        for order in &resolved {
            let value = eval_expr_bound(&order.expr, &row_scope, None, bindings)?;
            keys.push(crate::eval::expression_collation(&order.expr, &row_scope).normalize(value));
        }
        rows.push((keys, out));
    }
    if !resolved.is_empty() {
        rows.sort_by(|a, b| {
            for (i, order) in resolved.iter().enumerate() {
                let cmp = a.0[i].cmp(&b.0[i]);
                if cmp != Ordering::Equal {
                    return if order.desc { cmp.reverse() } else { cmp };
                }
            }
            Ordering::Equal
        });
    }
    let mut result = builder(context.config, bindings)?;
    for (_, row) in rows.into_iter().skip(offset).take(limit) {
        bindings.step(1)?;
        result.push(&row)?;
    }
    Ok(Output {
        columns,
        rows: result.finish()?,
    })
}
struct JoinStep<'a> {
    join: &'a crate::ast::Join,
    table: &'a Table,
    label: String,
    key: String,
    on: Option<Expr>,
    slot: usize,
}

fn expr_has_unqualified(expr: &Expr) -> bool {
    let mut pending = vec![expr];
    while let Some(expr) = pending.pop() {
        if matches!(expr, Expr::Column { table: None, .. }) {
            return true;
        }
        pending.extend(crate::validate::children(expr));
    }
    false
}

fn condition_ready(expr: &Expr, joined: &BTreeSet<String>, candidate: &str) -> bool {
    let mut pending = vec![expr];
    while let Some(expr) = pending.pop() {
        if let Expr::Column {
            table: Some(label), ..
        } = expr
        {
            let key = label.to_ascii_lowercase();
            if key != candidate && !joined.contains(&key) {
                return false;
            }
        }
        pending.extend(crate::validate::children(expr));
    }
    true
}

fn covering_scan(choice: &plan::CoveringChoice) -> IndexScan {
    match &choice.access {
        AccessPlan::Probe { key, .. } => IndexScan {
            position: choice.position,
            prefix: key.clone(),
            range_offset: None,
            lower: None,
            upper: None,
        },
        AccessPlan::Range {
            key, lower, upper, ..
        } => IndexScan {
            position: choice.position,
            prefix: key.clone(),
            range_offset: Some(key.len()),
            lower: lower.clone(),
            upper: upper.clone(),
        },
        _ => IndexScan {
            position: choice.position,
            prefix: Vec::new(),
            range_offset: None,
            lower: None,
            upper: None,
        },
    }
}

fn covering_plan(
    context: &Context<'_>,
    select: &Select,
    bindings: &Bindings<'_>,
) -> Result<Option<plan::CoveringChoice>> {
    let Some(from) = &select.from else {
        return Ok(None);
    };
    if !from.joins.is_empty() || from.arguments.is_some() || context.local(&from.name)?.is_some() {
        return Ok(None);
    }
    let table = context.table(&from.name)?;
    let label = crate::query::table_label(&from.name, &from.alias);
    let Some(choice) = plan::covering_choice(
        context.source.catalog(),
        table,
        select,
        &label,
        &from.name,
        bindings,
    ) else {
        return Ok(None);
    };
    let scan = covering_scan(&choice);
    if context.source.index_only_supported(&from.name, &scan)? {
        Ok(Some(choice))
    } else {
        Ok(None)
    }
}

fn index_row_scan<'a>(
    batches: IndexBatches<'a>,
    positions: Vec<usize>,
    width: usize,
) -> RowScan<'a> {
    Box::new(batches.flat_map(move |batch| -> Vec<Result<(u64, Row)>> {
        match batch {
            Ok(entries) => entries
                .into_iter()
                .map(|entry| {
                    if entry.values.len() != positions.len() {
                        return Err(Error::new("invalid index entry width"));
                    }
                    let mut row = vec![Value::Null; width];
                    for (value, position) in entry.values.into_iter().zip(positions.iter().copied())
                    {
                        if let Some(slot) = row.get_mut(position) {
                            *slot = value;
                        }
                    }
                    Ok((entry.id, row))
                })
                .collect(),
            Err(error) => vec![Err(error)],
        }
    }))
}

fn base_candidates<'a>(
    context: &'a Context<'_>,
    select: &Select,
    from: &crate::ast::TableRef,
    label: &str,
    bindings: &Bindings<'_>,
    covering: Option<&plan::CoveringChoice>,
) -> Result<RowScan<'a>> {
    if let Some(args) = from.arguments.as_deref() {
        return Ok(Box::new(crate::json::table::rows(
            &from.name,
            args,
            &Scope::default(),
            bindings,
        )?));
    }
    Ok(if context.local(&from.name)?.is_some() {
        context.scan(&from.name)?
    } else if let Some(choice) = covering {
        let table = context.table(&from.name)?;
        let scan = covering_scan(choice);
        let batches = context
            .source
            .index_only_batches(&from.name, &scan)?
            .ok_or_else(|| Error::new("covering index is unavailable"))?;
        index_row_scan(batches, choice.column_positions.clone(), table.columns.len())
    } else {
        let table = context.table(&from.name)?;

        let choice = plan::plan_access_details(
            context.source.catalog(),
            table,
            &[label.to_string(), from.name.clone()],
            from.joins.is_empty(),
            select.where_clause.as_ref(),
            bindings,
        );
        let required = if from.joins.is_empty() {
            plan::required_columns_for_covering(select, table, label)
        } else {
            None
        };
        let covered = required.as_ref().is_some_and(|required| {
            choice
                .index
                .as_ref()
                .is_some_and(|index| plan::covering_index(index, table, required))
        });
        if covered {
            let required: Vec<String> = required
                .as_ref()
                .map(|required| required.iter().cloned().collect())
                .unwrap_or_default();
            match &choice.plan {
                AccessPlan::Probe { columns, key, .. } => {
                    match context
                        .source
                        .covering_probe(&from.name, columns, &required, key)?
                    {
                        Some(rows) => rows,
                        None => access_rows(
                            context.source,
                            &from.name,
                            &choice.plan,
                            bindings,
                            context.config,
                        )?,
                    }
                }
                AccessPlan::Range {
                    position: _,
                    columns,
                    key,
                    range_column,
                    lower,
                    upper,
                } => {
                    match context.source.covering_range_probe(
                        &from.name,
                        columns,
                        &required,
                        key,
                        range_column,
                        lower.as_ref(),
                        upper.as_ref(),
                    )? {
                        Some(rows) => rows,
                        None => access_rows(
                            context.source,
                            &from.name,
                            &choice.plan,
                            bindings,
                            context.config,
                        )?,
                    }
                }
                _ => access_rows(
                    context.source,
                    &from.name,
                    &choice.plan,
                    bindings,
                    context.config,
                )?,
            }
        } else {
            access_rows(
                context.source,
                &from.name,
                &choice.plan,
                bindings,
                context.config,
            )?
        }
    })
}

fn source_planned(
    context: &Context<'_>,
    from: &crate::ast::TableRef,
    join_plan: &plan::JoinPlan,
    bindings: &Bindings<'_>,
) -> Result<(Relation, Names)> {
    let mut sources: Vec<(&Table, String, String)> = Vec::with_capacity(1 + from.joins.len());
    let base_label = crate::query::table_label(&from.name, &from.alias);
    sources.push((
        context.table(&from.name)?,
        base_label,
        from.name.clone(),
    ));
    for join in &from.joins {
        sources.push((
            context.table(&join.table)?,
            crate::query::table_label(&join.table, &join.alias),
            join.table.clone(),
        ));
    }
    let catalog = context.source.catalog();
    let first = join_plan.steps.first().ok_or_else(|| Error::new("empty join plan"))?;
    let table = sources[first.source].0;
    let label = &sources[first.source].1;
    let table_name = &sources[first.source].2;
    let mut names = crate::exec::column_names(label, &table.columns);
    let first_predicate = plan::conjoin(
        first
            .on
            .iter()
            .chain(first.filter.iter())
            .cloned()
            .collect(),
    );
    let choice = plan::plan_access_details(
        catalog,
        table,
        &[label.clone(), table_name.clone()],
        true,
        first_predicate.as_ref(),
        bindings,
    );
    let candidates = access_rows(
        context.source,
        table_name,
        &choice.plan,
        bindings,
        context.config,
    )?;
    let mut out = builder(context.config, bindings)?;
    let mut budget = crate::query_limits::QueryBudget::new(context.limits);
    let mut count = 0usize;
    let mut bytes = 0usize;
    for row in candidates {
        bindings.step(1)?;
        let (_, row) = row?;
        if let Some(condition) = &first.on {
            let scope = crate::exec::scope_from_row(&names, &row);
            if !sql_truthy(&eval_expr_bound(condition, &scope, None, bindings)?)? {
                continue;
            }
        }
        if let Some(filter) = &first.filter {
            let scope = crate::exec::scope_from_row(&names, &row);
            if !sql_truthy(&eval_expr_bound(filter, &scope, None, bindings)?)? {
                continue;
            }
        }
        budget.check_row_push(count)?;
        budget.charge_bytes(&mut bytes, payload(&row))?;
        count += 1;
        out.push(&row)?;
    }
    plan::record_actual(label, count as u64);
    let mut rows = out.finish()?;
    let mut blocks: Vec<(usize, usize, usize)> =
        vec![(first.source, 0, table.columns.len())];
    for step in join_plan.steps.iter().skip(1) {
        let right = sources[step.source].0;
        let right_label = &sources[step.source].1;
        let table_name = &sources[step.source].2;
        let on = step.on.clone();
        let left_names = names.clone();
        let right_names = crate::exec::column_names(right_label, &right.columns);
        let indexed = match &on {
            Some(condition) => {
                let pairs = join_equality_pairs(
                    condition,
                    right_label,
                    &right.columns,
                    &left_names,
                );
                let available: BTreeSet<String> = pairs
                    .iter()
                    .map(|(column, _)| column.to_ascii_lowercase())
                    .collect();
                plan::choose_equality_prefix_plan(catalog, right, &available).map(
                    |(columns, _)| {
                        let exprs = columns
                            .iter()
                            .map(|column| {
                                pairs
                                    .iter()
                                    .find(|(name, _)| name.eq_ignore_ascii_case(column))
                                    .map(|(_, expr)| expr.clone())
                                    .expect("planned join column")
                            })
                            .collect::<Vec<_>>();
                        (columns, exprs)
                    },
                )
            }
            None => None,
        };
        let mut use_index = indexed.is_some();
        let mut step_names = names.clone();
        step_names.extend(right_names.iter().cloned());
        let mut next = builder(context.config, bindings)?;
        count = 0;
        bytes = 0;
        for left in rows.iter()? {
            let left = left?;
            let probed: Option<RowScan<'_>> = if use_index {
                let (columns, exprs) = indexed.as_ref().expect("indexed join");
                let scope = crate::exec::scope_from_row(&left_names, &left);
                let mut values = Vec::with_capacity(exprs.len());
                let mut null = false;
                let mut failed = false;
                for expr in exprs {
                    match eval_expr_bound(expr, &scope, None, bindings) {
                        Ok(Value::Null) => {
                            null = true;
                            break;
                        }
                        Ok(value) => values.push(value),
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    use_index = false;
                    None
                } else if null {
                    Some(Box::new(std::iter::empty::<Result<(u64, Row)>>()) as RowScan<'_>)
                } else {
                    match context.source.probe(table_name, columns, &values)? {
                        Some(rows) => Some(rows),
                        None => {
                            use_index = false;
                            None
                        }
                    }
                }
            } else {
                None
            };
            let candidates: RowScan<'_> = match probed {
                Some(rows) => rows,
                None => context.scan(table_name)?,
            };
            for row in candidates {
                bindings.step(1)?;
                budget.take_join_pair()?;
                let (_, right_row) = row?;
                let mut combined = left.clone();
                combined.extend(right_row);
                let scope = crate::exec::scope_from_row(&step_names, &combined);
                let on_ok = on
                    .as_ref()
                    .map(|condition| {
                        eval_expr_bound(condition, &scope, None, bindings)
                            .and_then(|value| sql_truthy(&value))
                    })
                    .transpose()?
                    .unwrap_or(true);
                if !on_ok {
                    continue;
                }
                let filter_ok = step
                    .filter
                    .as_ref()
                    .map(|filter| {
                        eval_expr_bound(filter, &scope, None, bindings)
                            .and_then(|value| sql_truthy(&value))
                    })
                    .transpose()?
                    .unwrap_or(true);
                if filter_ok {
                    budget.check_row_push(count)?;
                    budget.charge_bytes(&mut bytes, payload(&combined))?;
                    count += 1;
                    next.push(&combined)?;
                }
            }
        }
        rows = next.finish()?;
        plan::record_actual(right_label, count as u64);
        let start = names.len();
        names.extend(right_names);
        blocks.push((step.source, start, right.columns.len()));
    }
    let mut ordered = blocks;
    ordered.sort_by_key(|(slot, _, _)| *slot);
    let mut indices = Vec::with_capacity(names.len());
    let mut final_names: Names = Vec::with_capacity(names.len());
    for (_, start, len) in &ordered {
        for (position, name) in names.iter().enumerate().skip(*start).take(*len) {
            indices.push(position);
            final_names.push(name.clone());
        }
    }
    if indices
        .iter()
        .enumerate()
        .any(|(position, &source)| position != source)
    {
        let mut reordered = builder(context.config, bindings)?;
        for row in rows.iter()? {
            bindings.step(1)?;
            let row = row?;
            let row: Row = indices
                .iter()
                .map(|&position| row[position].clone())
                .collect();
            reordered.push(&row)?;
        }
        rows = reordered.finish()?;
        names = final_names;
    }
    Ok((rows, names))
}

fn source(
    context: &Context<'_>,
    select: &Select,
    bindings: &Bindings<'_>,
    covering: Option<&plan::CoveringChoice>,
) -> Result<(Relation, Names)> {
    let Some(from) = &select.from else {
        let mut out = builder(context.config, bindings)?;
        out.push(&[])?;
        return Ok((out.finish()?, Vec::new()));
    };
    let mut has_local = context.local(&from.name)?.is_some();
    if !has_local {
        for join in &from.joins {
            if context.local(&join.table)?.is_some() {
                has_local = true;
                break;
            }
        }
    }
    if !has_local {
        if let Some(join_plan) = plan::plan_join_order(
            context.source.catalog(),
            from,
            select.where_clause.as_ref(),
            bindings,
        ) {
            return source_planned(context, from, &join_plan, bindings);
        }
    }
    // A lateral function may need any column on its left. Keep those
    // dependencies in declaration order instead of reordering by cost.
    let lateral = from.joins.iter().any(|j| j.arguments.is_some());
    let reversed = if !lateral
        && from.arguments.is_none()
        && from.joins.len() == 1
        && context.local(&from.name)?.is_none()
        && context.local(&from.joins[0].table)?.is_none()
    {
        plan::reverse_inner_join(
            context.source.catalog(),
            from,
            select.where_clause.as_ref(),
            bindings,
        )
    } else {
        None
    };
    let from = reversed.as_ref().unwrap_or(from);
    let table = context.source_table(&from.name, from.arguments.as_deref())?;
    let label = crate::query::table_label(&from.name, &from.alias);
    let mut names = crate::exec::column_names(&label, &table.columns);
    let mut out = builder(context.config, bindings)?;
    let mut budget = crate::query_limits::QueryBudget::new(context.limits);
    let mut count = 0usize;
    let mut bytes = 0;
    let candidates = base_candidates(context, select, from, &label, bindings, covering)?;
    for row in candidates {
        bindings.step(1)?;
        let (_, row) = row?;
        budget.check_row_push(count)?;
        budget.charge_bytes(&mut bytes, payload(&row))?;
        count += 1;
        out.push(&row)?;
    }
    plan::record_actual(&label, count as u64);
    let catalog = context.source.catalog();
    let mut steps: Vec<JoinStep<'_>> = Vec::with_capacity(from.joins.len());
    {
        let mut left_scope = crate::validate::table_scope(table, &label);
        for (position, join) in from.joins.iter().enumerate() {
            let right = context.source_table(&join.table, join.arguments.as_deref())?;
            let right_label = crate::query::table_label(&join.table, &join.alias);
            let on = crate::validate::join_condition(join, &left_scope, right, &right_label)?;
            steps.push(JoinStep {
                join,
                table: right,
                label: right_label.clone(),
                key: right_label.to_ascii_lowercase(),
                on,
                slot: if reversed.is_some() { 0 } else { position + 1 },
            });
            let right_scope = crate::validate::table_scope(right, &right_label);
            left_scope.entries.extend(right_scope.entries);
        }
    }
    let mut blocks: Vec<(usize, usize, usize)> =
        vec![(usize::from(reversed.is_some()), 0, table.columns.len())];
    let mut joined: BTreeSet<String> = BTreeSet::new();
    joined.insert(label.to_ascii_lowercase());
    let mut remaining: Vec<usize> = (0..steps.len()).collect();
    let mut rows = out.finish()?;
    while !remaining.is_empty() {
        let first_left = remaining
            .iter()
            .position(|&index| steps[index].join.kind == JoinKind::Left);
        let chosen = if lateral || first_left == Some(0) {
            0
        } else {
            let candidates = match first_left {
                Some(limit) => &remaining[..limit],
                None => &remaining[..],
            };
            let unqualified = candidates
                .iter()
                .any(|&index| steps[index].on.as_ref().is_some_and(expr_has_unqualified));
            if unqualified {
                0
            } else {
                let mut best: Option<(f64, usize)> = None;
                for (position, &index) in candidates.iter().enumerate() {
                    let step = &steps[index];
                    let Some(on) = &step.on else {
                        let cost = plan::scan_cost_of(catalog, step.table);
                        if best.as_ref().is_none_or(|(old, _)| cost < *old) {
                            best = Some((cost, position));
                        }
                        continue;
                    };
                    if !condition_ready(on, &joined, &step.key) {
                        continue;
                    }
                    let pairs = join_equality_pairs(on, &step.label, &step.table.columns, &names);
                    let available: BTreeSet<String> = pairs
                        .iter()
                        .map(|(column, _)| column.to_ascii_lowercase())
                        .collect();
                    let cost = if context.local(&step.join.table)?.is_some() {
                        plan::scan_cost_of(catalog, step.table)
                    } else {
                        match plan::choose_equality_prefix_plan(catalog, step.table, &available) {
                            Some((_, cost)) => cost,
                            None => plan::scan_cost_of(catalog, step.table),
                        }
                    };
                    if best.as_ref().is_none_or(|(old, _)| cost < *old) {
                        best = Some((cost, position));
                    }
                }
                best.map_or(0, |(_, position)| position)
            }
        };
        let step_index = remaining.remove(chosen);
        let step = &steps[step_index];
        let right = step.table;
        let right_label = step.label.clone();
        let on = step.on.clone();
        let left_names = names.clone();
        // Planner join probe: equalities between left expressions and leading
        // indexed right columns choose an index prefix. The complete ON
        // predicate still decides every match, so candidates may be a superset.
        let indexed = match &on {
            Some(condition)
                if step.join.arguments.is_none() && context.local(&step.join.table)?.is_none() =>
            {
                let pairs =
                    join_equality_pairs(condition, &right_label, &right.columns, &left_names);
                let available: BTreeSet<String> = pairs
                    .iter()
                    .map(|(column, _)| column.to_ascii_lowercase())
                    .collect();
                plan::choose_equality_prefix_plan(catalog, right, &available).map(|(columns, _)| {
                    let exprs = columns
                        .iter()
                        .map(|column| {
                            pairs
                                .iter()
                                .find(|(name, _)| name.eq_ignore_ascii_case(column))
                                .map(|(_, expr)| expr.clone())
                                .expect("planned join column")
                        })
                        .collect::<Vec<_>>();
                    (columns, exprs)
                })
            }
            _ => None,
        };
        let mut use_index = indexed.is_some();
        let right_names = crate::exec::column_names(&right_label, &right.columns);
        let mut step_names = names.clone();
        step_names.extend(right_names.iter().cloned());
        let mut next = builder(context.config, bindings)?;
        count = 0;
        bytes = 0;
        for left in rows.iter()? {
            let left = left?;
            let mut matched = false;
            let probed: Option<RowScan<'_>> = if let Some(args) = step.join.arguments.as_deref() {
                let scope = crate::exec::scope_from_row(&left_names, &left);
                Some(Box::new(crate::json::table::rows(
                    &step.join.table,
                    args,
                    &scope,
                    bindings,
                )?))
            } else if use_index {
                let (columns, exprs) = indexed.as_ref().expect("indexed join");
                let scope = crate::exec::scope_from_row(&left_names, &left);
                let mut values = Vec::with_capacity(exprs.len());
                let mut null = false;
                let mut failed = false;
                for expr in exprs {
                    match eval_expr_bound(expr, &scope, None, bindings) {
                        Ok(Value::Null) => {
                            null = true;
                            break;
                        }
                        Ok(value) => values.push(value),
                        // Fall back to the scan so the ON predicate reports
                        // the error in its original evaluation order.
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    use_index = false;
                    None
                } else if null {
                    // A required equality with NULL never matches any row.
                    Some(Box::new(std::iter::empty::<Result<(u64, Row)>>()) as RowScan<'_>)
                } else {
                    match context.source.probe(&step.join.table, columns, &values)? {
                        Some(rows) => Some(rows),
                        None => {
                            use_index = false;
                            None
                        }
                    }
                }
            } else {
                None
            };
            let candidates: RowScan<'_> = match probed {
                Some(rows) => rows,
                None => context.scan(&step.join.table)?,
            };
            for row in candidates {
                bindings.step(1)?;
                budget.take_join_pair()?;
                let (_, right_row) = row?;
                let mut row = left.clone();
                row.extend(right_row);
                let scope = crate::exec::scope_from_row(&step_names, &row);
                if on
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
            if !matched && step.join.kind == JoinKind::Left {
                let mut row = left;
                row.resize(row.len() + right.columns.len(), Value::Null);
                budget.check_row_push(count)?;
                budget.charge_bytes(&mut bytes, payload(&row))?;
                count += 1;
                next.push(&row)?;
            }
        }
        rows = next.finish()?;
        plan::record_actual(&step.label, count as u64);
        let start = names.len();
        names.extend(right_names);
        blocks.push((step.slot, start, right.columns.len()));
        joined.insert(step.key.clone());
    }
    let mut ordered = blocks.clone();
    ordered.sort_by_key(|(slot, _, _)| *slot);
    let mut indices = Vec::with_capacity(names.len());
    let mut final_names: Names = Vec::with_capacity(names.len());
    for (_, start, len) in &ordered {
        for (position, name) in names.iter().enumerate().skip(*start).take(*len) {
            indices.push(position);
            final_names.push(name.clone());
        }
    }
    if indices
        .iter()
        .enumerate()
        .any(|(position, &source)| position != source)
    {
        let mut reordered = builder(context.config, bindings)?;
        for row in rows.iter()? {
            bindings.step(1)?;
            let row = row?;
            let row: Row = indices
                .iter()
                .map(|&position| row[position].clone())
                .collect();
            reordered.push(&row)?;
        }
        rows = reordered.finish()?;
        names = final_names;
    }
    Ok((rows, names))
}

/// Collect `left_expr = right_column` (or the mirrored equality) pairs among
/// the top-level AND terms of a join condition. Each right column must belong
/// to the joined table; ambiguous unqualified names are left to evaluation.
pub(crate) fn join_equality_pairs(
    on: &Expr,
    right_label: &str,
    right_columns: &[crate::ast::ColumnDef],
    left_names: &[(Rc<str>, Rc<str>, Collation)],
) -> Vec<(String, Expr)> {
    fn terms<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
        if let Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } = expr
        {
            terms(left, out);
            terms(right, out);
        } else {
            out.push(expr);
        }
    }
    fn right_column(
        expr: &Expr,
        right_label: &str,
        right_columns: &[crate::ast::ColumnDef],
        left_names: &[(Rc<str>, Rc<str>, Collation)],
    ) -> Option<String> {
        let Expr::Column { table, name } = expr else {
            return None;
        };
        if !right_columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case(name))
        {
            return None;
        }
        match table {
            Some(label) if label.eq_ignore_ascii_case(right_label) => {}
            Some(_) => return None,
            None if left_names
                .iter()
                .any(|(_, column, _)| column.eq_ignore_ascii_case(name)) =>
            {
                return None
            }
            None => {}
        }
        Some(name.clone())
    }
    fn mentions_right(
        expr: &Expr,
        right_label: &str,
        right_columns: &[crate::ast::ColumnDef],
    ) -> bool {
        if let Expr::Column { table, name } = expr {
            if table
                .as_ref()
                .is_some_and(|label| label.eq_ignore_ascii_case(right_label))
                && right_columns
                    .iter()
                    .any(|column| column.name.eq_ignore_ascii_case(name))
            {
                return true;
            }
        }
        crate::validate::children(expr)
            .into_iter()
            .any(|child| mentions_right(child, right_label, right_columns))
    }
    enum ColumnCollation {
        NotColumn,
        Collation(Collation),
        Unresolved,
    }
    fn column_collation(
        expr: &Expr,
        right_label: &str,
        right_columns: &[crate::ast::ColumnDef],
        left_names: &[(Rc<str>, Rc<str>, Collation)],
    ) -> ColumnCollation {
        let Expr::Column { table, name } = expr else {
            return match expr {
                Expr::Cast { expr, .. } => {
                    column_collation(expr, right_label, right_columns, left_names)
                }
                _ => ColumnCollation::NotColumn,
            };
        };
        match table {
            Some(label) if label.eq_ignore_ascii_case(right_label) => {
                match right_columns
                    .iter()
                    .find(|column| column.name.eq_ignore_ascii_case(name))
                {
                    Some(column) => {
                        ColumnCollation::Collation(column.collation.unwrap_or_default())
                    }
                    None => ColumnCollation::Unresolved,
                }
            }
            Some(label) => {
                let mut found = None;
                for (candidate, column, collation) in left_names {
                    if column.eq_ignore_ascii_case(name)
                        && crate::eval::table_label_matches(candidate, label)
                    {
                        if found.is_some() {
                            return ColumnCollation::Unresolved;
                        }
                        found = Some(*collation);
                    }
                }
                found.map_or(ColumnCollation::Unresolved, ColumnCollation::Collation)
            }
            None => {
                let mut found = None;
                for (_, column, collation) in left_names {
                    if column.eq_ignore_ascii_case(name) {
                        if found.is_some() {
                            return ColumnCollation::Unresolved;
                        }
                        found = Some(*collation);
                    }
                }
                for column in right_columns {
                    if column.name.eq_ignore_ascii_case(name) {
                        if found.is_some() {
                            return ColumnCollation::Unresolved;
                        }
                        found = Some(column.collation.unwrap_or_default());
                    }
                }
                found.map_or(ColumnCollation::Unresolved, ColumnCollation::Collation)
            }
        }
    }
    fn binary_comparison(
        left: &Expr,
        right: &Expr,
        right_label: &str,
        right_columns: &[crate::ast::ColumnDef],
        left_names: &[(Rc<str>, Rc<str>, Collation)],
    ) -> bool {
        if let Some(collation) = crate::collation::explicit_collation(left)
            .or_else(|| crate::collation::explicit_collation(right))
        {
            return collation.is_binary();
        }
        for expr in [left, right] {
            match column_collation(expr, right_label, right_columns, left_names) {
                ColumnCollation::Collation(collation) if !collation.is_binary() => return false,
                ColumnCollation::Unresolved => return false,
                ColumnCollation::NotColumn | ColumnCollation::Collation(_) => {}
            }
        }
        true
    }
    let mut terms_list = Vec::new();
    terms(on, &mut terms_list);
    let mut pairs: Vec<(String, Expr)> = Vec::new();
    for term in terms_list {
        let Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } = term
        else {
            continue;
        };
        let pair = if let Some(column) = right_column(right, right_label, right_columns, left_names)
        {
            Some((column, left.as_ref().clone(), right.as_ref()))
        } else {
            right_column(left, right_label, right_columns, left_names)
                .map(|column| (column, right.as_ref().clone(), left.as_ref()))
        };
        if let Some((column, left_expr, right_expr)) = pair {
            if !mentions_right(&left_expr, right_label, right_columns)
                && binary_comparison(
                    &left_expr,
                    right_expr,
                    right_label,
                    right_columns,
                    left_names,
                )
                && !pairs
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(&column))
            {
                pairs.push((column, left_expr));
            }
        }
    }
    pairs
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
        filter: Option<&Expr>,
        bindings: &Bindings<'_>,
    ) -> Result<Value> {
        if matches!(args, [Expr::Star]) && filter.is_none() {
            return Ok(Value::Integer(
                i64::try_from(self.rows.len()).map_err(|_| Error::new("COUNT overflow"))?,
            ));
        }
        let rows = self.rows.iter()?.map(|row| {
            bindings.step(1)?;
            Ok(crate::exec::scope_from_row(self.names, &row?))
        });
        if !distinct {
            return crate::eval::accumulate(name, args, false, filter, rows, bindings);
        }
        // Keep the first spelling of each collated value. Sorting by ordinal
        // restores the scan order for string/JSON and numeric aggregates.
        let mut collation = None;
        let mut values = builder(self.config, bindings)?;
        for (index, row) in rows.enumerate() {
            let scope = row?;
            if !crate::eval::filter_passes(filter, &scope, bindings)? {
                continue;
            }
            let value = eval_expr_bound(&args[0], &scope, None, bindings)?;
            if !value.is_null() || crate::json::is_group(name) {
                collation
                    .get_or_insert_with(|| crate::eval::expression_collation(&args[0], &scope));
                values.push(&[value, ordinal(index as u64)])?;
            }
        }
        let collation = collation.unwrap_or_default();
        let compare = |a: &Row, b: &Row| collation.compare(&a[0], &b[0]);
        let values = values
            .finish()?
            .sort_by(|a, b| compare(a, b).then_with(|| a[1].cmp(&b[1])))?
            .dedup_sorted_by(compare)?
            .sort_by(|a, b| a[1].cmp(&b[1]))?;
        let mut acc = crate::eval::Aggregate::new(name, args, bindings)?;
        for row in values.iter()? {
            bindings.step(1)?;
            acc.add(&row?[..1], collation, bindings)?;
        }
        Ok(acc.finish())
    }
}

#[path = "disk_window.rs"]
mod disk_window;
#[path = "disk_stream.rs"]
mod streaming;

/// Count live row references, skipping overflow payloads. If the conservative
/// bound is inconclusive, rescan for the exact SQL byte budget. A tight bound
/// therefore never rejects rows solely because of their storage encoding.
fn leaf_count(
    context: &Context<'_>,
    select: &Select,
    bindings: &Bindings<'_>,
) -> Result<Option<i64>> {
    let Some(from) = &select.from else {
        return Ok(None);
    };
    if from.arguments.is_some()
        || !from.joins.is_empty()
        || select.where_clause.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
        || select.offset.is_some()
        || select.limit.is_some()
        || context.local(&from.name)?.is_some()
    {
        return Ok(None);
    }
    let Some(rows) = context.source.row_sizes(&from.name)? else {
        return Ok(None);
    };
    let overhead = context.table(&from.name)?.columns.len().saturating_mul(8);
    let budget = crate::query_limits::QueryBudget::new(context.limits);
    let mut count = 0;
    let mut bound = 0usize;
    for row in rows {
        bindings.step(1)?;
        let (_, size) = row?;
        budget.check_row_push(count)?;
        count += 1;
        bound = bound.saturating_add(size.saturating_add(overhead));
    }
    if bound > context.limits.max_intermediate_bytes {
        let mut bytes = 0;
        for row in context.scan(&from.name)? {
            bindings.step(1)?;
            budget.charge_bytes(&mut bytes, payload(&row?.1))?;
        }
    } else {
        bindings.step(count as u64)?;
    }
    bindings.step(2)?;
    Ok(Some(
        i64::try_from(count).map_err(|_| Error::new("COUNT overflow"))?,
    ))
}

fn select_rows(
    context: &Context<'_>,
    select: &Select,
    bindings: &Bindings<'_>,
    prefix: Option<usize>,
) -> Result<Output> {
    let mut plan = crate::exec::plan_select(context.source.catalog(), select, bindings)?;
    let covering = covering_plan(context, select, bindings)?;
    let bare_count = plan.projections.len() == 1
        && matches!(
            plan.projections[0].expr.as_ref(),
            Expr::Function {
                name,
                args,
                distinct: false,
                filter: None
            } if name.eq_ignore_ascii_case("count") && matches!(args.as_slice(), [Expr::Star])
        );
    if bare_count && (covering.is_none() || context.limits.max_intermediate_bytes != usize::MAX) {
        let counted = leaf_count(context, select, bindings)?;
        if let Some(n) = counted {
            let mut out = builder(context.config, bindings)?;
            out.push(&[Value::Integer(n)])?;
            return Ok(Output {
                columns: plan.names,
                rows: out.finish()?,
            });
        }
    }
    let rewritten = covering.as_ref().and_then(|choice| {
        (choice.residual_where != select.where_clause).then(|| {
            let mut select = select.clone();
            select.where_clause = choice.residual_where.clone();
            select
        })
    });
    let select = rewritten.as_ref().unwrap_or(select);
    if let Some(rows) =
        streaming::simple(context, select, &plan, bindings, prefix, covering.as_ref())?
    {
        return Ok(Output {
            columns: plan.names,
            rows,
        });
    }
    let binding = crate::validate::source_scope(context.source.catalog(), &select.from, bindings)?;
    let (source, mut names) = source(context, select, bindings, covering.as_ref())?;
    let mut filtered = if let Some(predicate) = &select.where_clause {
        let mut filtered = builder(context.config, bindings)?;
        for row in source.iter()? {
            bindings.step(1)?;
            let row = row?;
            let scope = crate::exec::scope_from_row(&names, &row);
            if sql_truthy(&eval_expr_bound(predicate, &scope, None, bindings)?)? {
                filtered.push(&row)?;
            }
        }
        filtered.finish()?
    } else {
        bindings.step(source.len())?;
        source
    };
    // Window functions: evaluate each call over the filtered rows and append
    // its value as a synthetic column that rewritten projections/ORDER BY read.
    let has_windows = plan
        .projections
        .iter()
        .any(|projection| crate::eval::contains_window(&projection.expr))
        || plan
            .order_by
            .iter()
            .any(|order| crate::eval::contains_window(&order.expr));
    let mut order_exprs = Vec::new();
    if has_windows {
        let mut windows = Vec::new();
        let order_input = plan.order_by.clone();
        order_exprs = plan.rewrite_windows(&order_input, &mut windows);
        filtered = disk_window::extend(filtered, &names, &windows, context.config, bindings)?;
        for slot in 0..windows.len() {
            names.push((
                Rc::from("__rusql_window"),
                Rc::from(format!("w{slot}")),
                Collation::Binary,
            ));
        }
    }
    let mut output = builder(context.config, bindings)?;
    let direct = !select.distinct
        && plan.order_by.is_empty()
        && select.limit.is_none()
        && select.offset.is_none();
    let mut sequence = 0u64;
    let mut emit = |scope: &Scope, bound: &Bindings<'_>| -> Result<()> {
        if let Some(having) = &plan.having {
            if !sql_truthy(&eval_expr_bound(having, scope, None, bound)?)? {
                return Ok(());
            }
        }
        let mut values = Vec::with_capacity(plan.projections.len());
        for projection in &plan.projections {
            values.push(eval_expr_bound(&projection.expr, scope, None, bound)?);
        }
        if direct {
            bound.step(1)?;
            return output.push(&values);
        }
        // Evaluate ordering with this group's disk lease alive, but report its
        // error only after all projections and DISTINCT have finished.
        let keys = plan
            .order_by
            .iter()
            .enumerate()
            .map(|(index, order)| {
                let expr = if order_exprs.is_empty() {
                    &order.expr
                } else {
                    &order_exprs[index]
                };
                if let Expr::Column { table: None, name } = expr {
                    if let Some(index) =
                        plan.names.iter().position(|n| n.eq_ignore_ascii_case(name))
                    {
                        return Ok(crate::eval::expression_collation(expr, scope)
                            .normalize(values[index].clone()));
                    }
                }
                let value = eval_expr_bound(expr, scope, None, bound)?;
                Ok(crate::eval::expression_collation(expr, scope).normalize(value))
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
                record.resize(record.len() + plan.order_by.len(), Value::Null);
            }
        }
        output.push(&record)
    };
    if plan.aggregated {
        if plan.group_by.is_empty() {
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
            let key_count = plan.group_by.len();
            let mut keyed = builder(context.config, bindings)?;
            for row in filtered.iter()? {
                let row = row?;
                let scope = crate::exec::scope_from_row(&names, &row);
                let mut item = plan
                    .group_by
                    .iter()
                    .map(|e| {
                        let value = eval_expr_bound(e, &scope, None, bindings)?;
                        Ok(crate::eval::expression_collation(e, &scope).normalize(value))
                    })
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
    if direct {
        return Ok(Output {
            columns: plan.names,
            rows: records,
        });
    }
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
    Ok(Output {
        columns: plan.names,
        rows: result.finish()?,
    })
}

fn compound(
    context: &Context<'_>,
    query: &CompoundSelect,
    bindings: &Bindings<'_>,
) -> Result<Output> {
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
        let branch = select_rows(context, operand, bindings, None)?;
        if index == 0 {
            columns = branch.columns;
        }
        let operator = (index > 0).then(|| query.operators[index - 1]);
        if matches!(
            operator,
            Some(
                CompoundOperator::Intersect
                    | CompoundOperator::IntersectAll
                    | CompoundOperator::Except
                    | CompoundOperator::ExceptAll
            )
        ) {
            let intersect = matches!(
                operator,
                Some(CompoundOperator::Intersect | CompoundOperator::IntersectAll)
            );
            let all = matches!(
                operator,
                Some(CompoundOperator::IntersectAll | CompoundOperator::ExceptAll)
            );
            rows = set_operator(
                context,
                bindings,
                &rows,
                &branch.rows,
                columns.len(),
                intersect,
                all,
            )?;
        } else {
            let mut joined = builder(context.config, bindings)?;
            for row in rows.iter()?.chain(branch.rows.iter()?) {
                bindings.step(1)?;
                joined.push(&row?)?;
            }
            rows = joined.finish()?;
        }
        if operator == Some(CompoundOperator::Union) {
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
                let position = match &order.expr {
                    Expr::Literal(Value::Integer(k)) => {
                        if *k < 1 || *k as usize > columns.len() {
                            return Err(Error::new("compound ORDER BY term out of range"));
                        }
                        *k as usize - 1
                    }
                    Expr::Column { table: None, name } => columns
                        .iter()
                        .position(|n| n.eq_ignore_ascii_case(name))
                        .ok_or_else(|| Error::new("unknown compound ORDER BY column"))?,
                    _ => {
                        return Err(Error::new(
                            "compound ORDER BY requires output name or ordinal",
                        ))
                    }
                };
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
    Ok(Output {
        columns,
        rows: result.finish()?,
    })
}

/// INTERSECT/EXCEPT (and their ALL forms) over two disk relations. One row
/// buffer is held per group; both input sides are sorted on disk.
fn set_operator(
    context: &Context<'_>,
    bindings: &Bindings<'_>,
    left: &Relation,
    right: &Relation,
    width: usize,
    intersect: bool,
    all: bool,
) -> Result<Relation> {
    let mut keyed = builder(context.config, bindings)?;
    for (index, row) in left.iter()?.enumerate() {
        bindings.step(1)?;
        let row = row?;
        let mut record = vec![Value::Integer(0), ordinal(index as u64)];
        record.extend(row);
        keyed.push(&record)?;
    }
    for row in right.iter()? {
        bindings.step(1)?;
        let row = row?;
        let mut record = vec![Value::Integer(1), Value::Null];
        record.extend(row);
        keyed.push(&record)?;
    }
    let sorted = keyed
        .finish()?
        .sort_by(|a, b| a[2..2 + width].cmp(&b[2..2 + width]).then(a[0].cmp(&b[0])))?;
    let mut out = builder(context.config, bindings)?;
    let mut current: Option<Row> = None;
    let mut left_ords: Vec<Value> = Vec::new();
    let mut first_left: Option<Row> = None;
    let mut right_count = 0usize;
    let flush = |out: &mut RelationBuilder,
                 left_ords: &mut Vec<Value>,
                 first_left: &mut Option<Row>,
                 right_count: usize|
     -> Result<()> {
        if !left_ords.is_empty() {
            left_ords.sort();
            let take = if all {
                if intersect {
                    left_ords.len().min(right_count)
                } else {
                    left_ords.len().saturating_sub(right_count)
                }
            } else if intersect {
                usize::from(right_count > 0)
            } else {
                usize::from(right_count == 0)
            };
            if take > 0 {
                if let Some(row) = first_left.as_ref() {
                    for ord in left_ords.iter().take(take) {
                        let mut record = vec![ord.clone()];
                        record.extend(row.iter().cloned());
                        out.push(&record)?;
                    }
                }
            }
        }
        left_ords.clear();
        *first_left = None;
        Ok(())
    };
    for row in sorted.iter()? {
        bindings.step(1)?;
        let row = row?;
        let key = &row[2..2 + width];
        if current.as_deref() != Some(key) {
            flush(&mut out, &mut left_ords, &mut first_left, right_count)?;
            current = Some(key.to_vec());
            right_count = 0;
        }
        if row[0] == Value::Integer(0) {
            if first_left.is_none() {
                first_left = Some(key.to_vec());
            }
            left_ords.push(row[1].clone());
        } else {
            right_count += 1;
        }
    }
    flush(&mut out, &mut left_ords, &mut first_left, right_count)?;
    let ordered = out.finish()?.sort_by(|a, b| a[0].cmp(&b[0]))?;
    let mut result = builder(context.config, bindings)?;
    for row in ordered.iter()? {
        bindings.step(1)?;
        result.push(&row?[1..])?;
    }
    result.finish()
}
