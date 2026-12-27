//! Cost-based access-path choice for disk table reads.
//!
//! The planner reads top-level AND predicates, matches equality and range
//! terms against declared and constraint-backed indexes (including collated,
//! expression and partial indexes), estimates candidate cost from persisted
//! `ANALYZE` table/index cardinalities when available and fixed selectivity
//! factors otherwise, and returns one access path. The executor always
//! rechecks the full predicate, so candidate scans may return extra rows but
//! never miss a match.
use crate::ast::{BinaryOp, Collation, Expr, TableConstraint, UnaryOp};
use crate::catalog::{Catalog, IndexKey, Table};
use crate::params::Bindings;
use crate::stats::{self, TableStats};
use crate::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

/// Fixed row estimate used while no table statistics are persisted.
const ESTIMATED_ROWS: f64 = 1024.0;
/// Selectivity assumed for one equality column without persisted statistics.
const EQUALITY_SELECTIVITY: f64 = 0.02;
/// Selectivity assumed for one range bound, applied to the prefix estimate.
const RANGE_SELECTIVITY: f64 = 0.25;
/// Small row-visit overhead factor for indexed paths so a filter matching most
/// rows prefers a scan when statistics say the index is not selective.
const INDEX_ROW_FACTOR: f64 = 1.1;
/// Join selectivity assumed when no column sketch is available.
const DEFAULT_JOIN_SELECTIVITY: f64 = 0.1;
/// Index key components with a larger encoded size are stored as fixed-size
/// digests, so range bounds on such values cannot use an ordered index scan.
pub(crate) const INLINE_KEY_BYTES: usize = 32;

fn inline_range_value(value: &Value) -> bool {
    value.encoded_len() <= INLINE_KEY_BYTES
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AccessPlan {
    /// Full table scan.
    Scan,
    /// Equality probe on a leading prefix of an index's columns.
    Probe {
        position: usize,
        columns: Vec<String>,
        key: Vec<Value>,
    },
    /// Equality on a leading prefix plus bounds on the next index column.
    Range {
        position: usize,
        columns: Vec<String>,
        key: Vec<Value>,
        range_column: String,
        lower: Option<(Value, bool)>,
        upper: Option<(Value, bool)>,
    },
    /// Union of equality/range index probes for disjunctions or `IN` lists.
    Union { branches: Vec<AccessPlan> },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IndexInfo {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub unique: bool,
    pub keys: Vec<IndexKey>,
    pub where_clause: Option<Expr>,
}

fn unwrap_constraint(mut constraint: &TableConstraint) -> &TableConstraint {
    while let TableConstraint::Named {
        constraint: inner, ..
    } = constraint
    {
        constraint = inner;
    }
    constraint
}

fn simple_constraint_columns(table: &Table, columns: &[String]) -> Vec<IndexKey> {
    columns
        .iter()
        .map(|name| IndexKey {
            expr: Expr::Column {
                table: None,
                name: name.clone(),
            },
            collation: table
                .column_index(name)
                .and_then(|position| table.columns[position].collation)
                .unwrap_or_default(),
        })
        .collect()
}

fn same_simple_columns(table: &Table, keys: &[IndexKey], columns: &[String]) -> bool {
    keys.len() == columns.len() && keys.iter().zip(columns).all(|(key, column)| {
        matches!(&key.expr, Expr::Column { table: None, name } if name.eq_ignore_ascii_case(column))
            && key.collation
                == table
                    .column_index(column)
                    .map(|position| table.columns[position].collation.unwrap_or_default())
                    .unwrap_or_default()
    })
}

/// Every index the disk store maintains for a table: declared indexes plus
/// PRIMARY KEY / UNIQUE constraints, in the same order disk writes use.
pub(crate) fn index_definitions(catalog: &Catalog, table: &Table) -> Vec<IndexInfo> {
    let mut out: Vec<IndexInfo> = table
        .indexes
        .values()
        .map(|index| IndexInfo {
            name: Some(index.name.clone()),
            columns: index.columns.clone(),
            unique: index.unique,
            keys: index.keys.clone(),
            where_clause: index.where_clause.clone(),
        })
        .collect();
    for constraint in catalog.constraints_for_table(table).into_iter().flatten() {
        if let TableConstraint::PrimaryKey { columns } | TableConstraint::Unique { columns } =
            unwrap_constraint(constraint)
        {
            if let Some(existing) = out.iter_mut().find(|existing| {
                existing.where_clause.is_none()
                    && same_simple_columns(table, &existing.keys, columns)
            }) {
                // A redundant user index can provide the physical keys, but
                // must retain the constraint's uniqueness during validation.
                existing.unique = true;
            } else {
                out.push(IndexInfo {
                    name: None,
                    columns: columns.clone(),
                    unique: true,
                    keys: simple_constraint_columns(table, columns),
                    where_clause: None,
                });
            }
        }
    }
    out
}

struct Term {
    expr: Expr,
    collation: Collation,
    equality: Option<Value>,
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
    in_values: Option<Vec<Value>>,
}

fn constant(expr: &Expr, bindings: &Bindings<'_>) -> Option<Value> {
    match expr {
        Expr::Literal(value) => Some(value.clone()),
        Expr::Parameter(parameter) => bindings.get(parameter.slot).ok().cloned(),
        Expr::Collate { expr, .. } => constant(expr, bindings),
        Expr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => match constant(expr, bindings)? {
            Value::Integer(value) => Some(Value::Integer(value.checked_neg()?)),
            Value::Real(value) => Some(Value::Real(-value)),
            _ => None,
        },
        _ => None,
    }
}

fn flipped(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        other => other,
    }
}

struct TermCollector<'a> {
    table: &'a Table,
    labels: &'a [String],
    allow_unqualified: bool,
    bindings: &'a Bindings<'a>,
    terms: Vec<Term>,
}

impl TermCollector<'_> {
    fn column_collation(&self, expr: &Expr) -> Option<Collation> {
        match expr {
            Expr::Column { name, .. } => self
                .table
                .column_index(name)
                .map(|position| self.table.columns[position].collation.unwrap_or_default()),
            Expr::Cast { expr, .. } => self.column_collation(expr),
            _ => None,
        }
    }

    fn refs_target(&self, expr: &Expr) -> bool {
        let mut pending = vec![expr];
        while let Some(expr) = pending.pop() {
            if let Expr::Column { table, .. } = expr {
                match table {
                    Some(label) => {
                        if !self.labels.iter().any(|candidate| {
                            candidate.eq_ignore_ascii_case(label)
                                || crate::eval::table_label_matches(candidate, label)
                                || crate::eval::table_label_matches(label, candidate)
                        }) {
                            return false;
                        }
                    }
                    None if !self.allow_unqualified => return false,
                    None => {}
                }
            }
            pending.extend(crate::validate::children(expr));
        }
        true
    }

    fn term(&mut self, expr: &Expr, collation: Collation) -> &mut Term {
        let position = self.terms.iter().position(|term| {
            term.collation == collation && crate::index::key_expressions_match(&term.expr, expr)
        });
        let position = match position {
            Some(position) => position,
            None => {
                self.terms.push(Term {
                    expr: expr.clone(),
                    collation,
                    equality: None,
                    lower: None,
                    upper: None,
                    in_values: None,
                });
                self.terms.len() - 1
            }
        };
        &mut self.terms[position]
    }

    fn add_lower(&mut self, expr: &Expr, collation: Collation, value: Value, inclusive: bool) {
        if value.is_null() {
            return;
        }
        let term = self.term(expr, collation);
        let replace = match &term.lower {
            None => true,
            Some((old, old_inclusive)) => match collation.compare(&value, old) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Equal => *old_inclusive && !inclusive,
                std::cmp::Ordering::Less => false,
            },
        };
        if replace {
            term.lower = Some((value, inclusive));
        }
    }

    fn add_upper(&mut self, expr: &Expr, collation: Collation, value: Value, inclusive: bool) {
        if value.is_null() {
            return;
        }
        let term = self.term(expr, collation);
        let replace = match &term.upper {
            None => true,
            Some((old, old_inclusive)) => match collation.compare(&value, old) {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Equal => *old_inclusive && !inclusive,
                std::cmp::Ordering::Greater => false,
            },
        };
        if replace {
            term.upper = Some((value, inclusive));
        }
    }

    fn visit(&mut self, expr: &Expr) {
        if let Expr::InList {
            expr: target,
            list,
            negated: false,
        } = expr
        {
            if self.refs_target(target) {
                let collation = crate::collation::comparison_collation(
                    target,
                    list.first().unwrap_or(target),
                    &|candidate| self.column_collation(candidate),
                );
                let mut values = Vec::new();
                let mut constant_list = true;
                for item in list {
                    match constant(item, self.bindings) {
                        Some(Value::Null) => {}
                        Some(value) => values.push(collation.normalize(value)),
                        None => {
                            constant_list = false;
                            break;
                        }
                    }
                }
                if constant_list && !values.is_empty() {
                    values.sort();
                    values.dedup();
                    let term = self.term(target, collation);
                    if term.in_values.is_none() {
                        term.in_values = Some(values);
                    }
                }
            }
            return;
        }
        let Expr::Binary { left, op, right } = expr else {
            if let Expr::Between {
                expr,
                low,
                high,
                negated: false,
            } = expr
            {
                if self.refs_target(expr) {
                    if let (Some(low_value), Some(high_value)) =
                        (constant(low, self.bindings), constant(high, self.bindings))
                    {
                        let collation =
                            crate::collation::comparison_collation(expr, low, &|candidate| {
                                self.column_collation(candidate)
                            });
                        self.add_lower(expr, collation, low_value, true);
                        let collation =
                            crate::collation::comparison_collation(expr, high, &|candidate| {
                                self.column_collation(candidate)
                            });
                        self.add_upper(expr, collation, high_value, true);
                    }
                }
            }
            return;
        };
        if *op == BinaryOp::And {
            self.visit(left);
            self.visit(right);
            return;
        }
        if *op == BinaryOp::Or {
            // Disjunctions do not provide safe bounds by themselves.
            return;
        }
        let pair = match (
            constant(left, self.bindings),
            constant(right, self.bindings),
        ) {
            (None, Some(value)) if self.refs_target(left) => {
                Some((left.as_ref(), *op, value, right.as_ref()))
            }
            (Some(value), None) if self.refs_target(right) => {
                Some((right.as_ref(), flipped(*op), value, left.as_ref()))
            }
            _ => None,
        };
        let Some((target, op, value, bound_expr)) = pair else {
            return;
        };
        let collation = crate::collation::comparison_collation(target, bound_expr, &|candidate| {
            self.column_collation(candidate)
        });
        match op {
            BinaryOp::Eq => {
                if !value.is_null() {
                    let term = self.term(target, collation);
                    if term.equality.is_none() {
                        term.equality = Some(value);
                    }
                }
            }
            BinaryOp::Lt => self.add_upper(target, collation, value, false),
            BinaryOp::LtEq => self.add_upper(target, collation, value, true),
            BinaryOp::Gt => self.add_lower(target, collation, value, false),
            BinaryOp::GtEq => self.add_lower(target, collation, value, true),
            _ => {}
        }
    }

    fn find(&self, expr: &Expr, collation: Collation) -> Option<&Term> {
        self.terms.iter().find(|term| {
            term.collation == collation && crate::index::key_expressions_match(&term.expr, expr)
        })
    }
}

/// An outer page of a single table in INTEGER PRIMARY KEY order. The key
/// is unique and non-null, so no sort tie-breaker is needed in either direction.
pub(crate) struct PrimaryPage {
    pub index: String,
    pub descending: bool,
    pub key_only: bool,
    pub lower: Option<(i64, bool)>,
    pub upper: Option<(i64, bool)>,
}

impl PrimaryPage {
    fn constrain(&mut self, op: BinaryOp, n: i64) {
        if matches!(op, BinaryOp::Eq | BinaryOp::Gt | BinaryOp::GtEq) {
            let bound = (n, op != BinaryOp::Gt);
            // An exclusive endpoint wins on equal keys, in either direction.
            if self
                .lower
                .is_none_or(|(old, incl)| n > old || (n == old && incl))
            {
                self.lower = Some(bound);
            }
        }
        if matches!(op, BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq) {
            let bound = (n, op != BinaryOp::Lt);
            self.upper = Some(self.upper.map_or(bound, |old| old.min(bound)));
        }
    }
}

pub(crate) fn primary_page(
    table: &Table,
    select: &crate::ast::Select,
    plan: &crate::exec::SelectPlan<'_>,
    b: &Bindings<'_>,
) -> Option<PrimaryPage> {
    let from = select.from.as_ref()?;
    let [order] = plan.order_by.as_slice() else {
        return None;
    };
    if !from.joins.is_empty()
        || select.distinct
        || plan.aggregated
        || plan.having.is_some()
        || !plan.group_by.is_empty()
    {
        return None;
    }
    let label = crate::query::table_label(&from.name, &from.alias);
    let primary = table.integer_primary_key()?;
    let (_, index) = table.integer_primary_index()?;
    let column = |expr: &Expr| match expr {
        Expr::Column {
            table: qualifier,
            name,
        } if qualifier
            .as_ref()
            .is_none_or(|q| q.eq_ignore_ascii_case(&label)) =>
        {
            table.column_index(name)
        }
        _ => None,
    };
    if column(&order.expr)? != primary {
        return None;
    }
    let mut page = PrimaryPage {
        index: index.name.clone(),
        descending: order.desc,
        key_only: true,
        lower: None,
        upper: None,
    };
    for item in &plan.projections {
        page.key_only &= column(&item.expr)? == primary;
    }
    // Restrict early stopping to side-effect-free comparisons. Keep the
    // usual evaluator for arbitrary expressions, aliases and subqueries.
    let mut pending = select.where_clause.iter().collect::<Vec<_>>();
    while let Some(expr) = pending.pop() {
        match expr {
            Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
            } => {
                pending.extend([left.as_ref(), right.as_ref()]);
            }
            Expr::Binary { left, op, right }
                if matches!(
                    op,
                    BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
                ) =>
            {
                let (pos, op, bound) = if let Some(pos) = column(left) {
                    (pos, *op, constant(right, b)?)
                } else {
                    (column(right)?, flipped(*op), constant(left, b)?)
                };
                if pos == primary {
                    let Value::Integer(n) = bound else {
                        return None;
                    };
                    page.constrain(op, n);
                } else {
                    page.key_only = false;
                }
            }
            Expr::Between {
                expr,
                low,
                high,
                negated: false,
            } if column(expr) == Some(primary) => {
                let (Value::Integer(low), Value::Integer(high)) =
                    (constant(low, b)?, constant(high, b)?)
                else {
                    return None;
                };
                page.constrain(BinaryOp::GtEq, low);
                page.constrain(BinaryOp::LtEq, high);
            }
            _ => return None,
        }
    }
    // Leave filters without a primary bound to the cost-based planner,
    // which can seek a more selective secondary index.
    if select.where_clause.is_some() && page.lower.is_none() && page.upper.is_none() {
        return None;
    }
    Some(page)
}

fn table_rows(stats: Option<&TableStats>) -> f64 {
    stats::table_rows(stats).unwrap_or(ESTIMATED_ROWS)
}

fn prefix_rows(rows: f64, stats: Option<&TableStats>, index: &IndexInfo, prefix: usize) -> f64 {
    let key = stats::index_key(index.name.as_deref(), &index.columns);
    stats::prefix_estimate(stats, &key, prefix)
        .unwrap_or_else(|| rows * EQUALITY_SELECTIVITY.powi(prefix as i32))
}

fn scan_cost(rows: f64) -> f64 {
    rows
}

/// Estimated full-scan cardinality/cost for one table.
pub(crate) fn scan_cost_of(catalog: &Catalog, table: &Table) -> f64 {
    scan_cost(table_rows(
        catalog.stats.get(&table.name.to_ascii_lowercase()),
    ))
}

fn probe_cost(rows: f64, estimated: f64) -> f64 {
    rows.max(1.0).log2() + estimated.max(0.0) * INDEX_ROW_FACTOR
}

fn unique_probe_cost(rows: f64) -> f64 {
    rows.max(1.0).log2() + 1.0
}

fn range_cost(rows: f64, estimated_range: f64) -> f64 {
    rows.max(1.0).log2() + estimated_range.max(0.0) * INDEX_ROW_FACTOR
}

/// Chosen access path plus the index descriptor, estimated cost and estimated
/// output rows after applying the predicate.
#[derive(Clone, Debug)]
pub(crate) struct AccessChoice {
    pub plan: AccessPlan,
    pub index: Option<IndexInfo>,
    pub cost: f64,
    pub estimated_rows: f64,
}

/// A covering index-only plan: the executor reads the selected index entries
/// and reconstructs only the referenced columns, without fetching table rows.
#[derive(Clone, Debug)]
pub(crate) struct CoveringChoice {
    pub position: usize,
    pub index: IndexInfo,
    pub column_positions: Vec<usize>,
    pub access: AccessPlan,
    pub residual_where: Option<Expr>,
    pub estimated_rows: f64,
}

fn choose(
    best: &mut Option<(f64, AccessPlan, Option<IndexInfo>)>,
    cost: f64,
    plan: AccessPlan,
    index: Option<IndexInfo>,
) {
    if best.as_ref().is_none_or(|(old, _, _)| cost < *old) {
        *best = Some((cost, plan, index));
    }
}

fn or_branches(expr: &Expr) -> Option<Vec<&Expr>> {
    let Expr::Binary {
        left,
        op: BinaryOp::Or,
        right,
    } = expr
    else {
        return None;
    };
    let mut branches = Vec::new();
    for side in [left.as_ref(), right.as_ref()] {
        match or_branches(side) {
            Some(mut nested) => branches.append(&mut nested),
            None => branches.push(side),
        }
    }
    Some(branches)
}

fn plain_index_column(index: &IndexInfo, position: usize) -> Option<String> {
    match &index.keys.get(position)?.expr {
        Expr::Column { table: None, name } => Some(name.to_ascii_lowercase()),
        _ => None,
    }
}

/// Estimate rows matching an equality prefix, using the sampled leading-column
/// sketch when available and the exact persisted prefix cardinality otherwise.
fn equality_prefix_estimate(
    rows: f64,
    stats: Option<&TableStats>,
    index: &IndexInfo,
    key: &[Value],
    prefix: usize,
) -> f64 {
    let base = prefix_rows(rows, stats, index, prefix);
    if key.len() != 1 {
        return base;
    }
    let Some(column) = plain_index_column(index, 0) else {
        return base;
    };
    let Some(column_stats) = stats::column_stats(stats, &column) else {
        return base;
    };
    if column_stats.sample_count(&key[0]) == 0 {
        return base;
    }
    column_stats
        .equality_rows(&key[0])
        .map_or(base, |estimate| estimate.max(0.0))
}

fn range_estimate_rows(
    rows: f64,
    stats: Option<&TableStats>,
    index: &IndexInfo,
    key: &[Value],
    prefix: usize,
    lower: Option<(&Value, bool)>,
    upper: Option<(&Value, bool)>,
) -> f64 {
    let prefix_estimate = equality_prefix_estimate(rows, stats, index, key, prefix);
    let column = plain_index_column(index, prefix);
    if let Some(column) = column {
        if let Some(column_stats) = stats::column_stats(stats, &column) {
            if prefix == 0 {
                if let Some(estimate) = column_stats.range_rows(lower, upper) {
                    return estimate.max(0.0);
                }
            } else if let Some(fraction) = column_stats.range_fraction(lower, upper) {
                return (prefix_estimate * fraction).max(0.0);
            }
        }
    }
    if prefix == 0 {
        rows * RANGE_SELECTIVITY
    } else {
        prefix_estimate * RANGE_SELECTIVITY
    }
}

fn plan_terms(
    indexes: Vec<IndexInfo>,
    collector: &TermCollector<'_>,
    predicate: &Expr,
    stats: Option<&TableStats>,
) -> AccessChoice {
    let rows = table_rows(stats);
    let mut best: Option<(f64, AccessPlan, Option<IndexInfo>)> = None;
    for (position, index) in indexes.into_iter().enumerate() {
        if index.keys.is_empty() {
            continue;
        }
        if let Some(where_clause) = &index.where_clause {
            if !crate::index::predicate_implies(predicate, where_clause) {
                continue;
            }
        }
        let mut key = Vec::new();
        for key_def in &index.keys {
            match collector
                .find(&key_def.expr, key_def.collation)
                .and_then(|term| term.equality.as_ref())
            {
                Some(value) => key.push(key_def.collation.normalize(value.clone())),
                None => break,
            }
        }
        let prefix = key.len();
        if prefix == index.keys.len() {
            let cost = if index.unique {
                unique_probe_cost(rows)
            } else {
                probe_cost(
                    rows,
                    equality_prefix_estimate(rows, stats, &index, &key, prefix),
                )
            };
            choose(
                &mut best,
                cost,
                AccessPlan::Probe {
                    position,
                    columns: index.columns[..prefix].to_vec(),
                    key,
                },
                Some(index),
            );
            continue;
        }
        if prefix > 0 {
            choose(
                &mut best,
                probe_cost(
                    rows,
                    equality_prefix_estimate(rows, stats, &index, &key, prefix),
                ),
                AccessPlan::Probe {
                    position,
                    columns: index.columns[..prefix].to_vec(),
                    key: key.clone(),
                },
                Some(index.clone()),
            );
        }
        let range_key = &index.keys[prefix];
        if let Some(term) = collector.find(&range_key.expr, range_key.collation) {
            if let Some(values) = &term.in_values {
                let mut normalized: Vec<Value> = values
                    .iter()
                    .map(|value| range_key.collation.normalize(value.clone()))
                    .collect();
                normalized.sort();
                normalized.dedup();
                if !normalized.is_empty() {
                    let branch_columns = index.columns[..=prefix].to_vec();
                    let mut branches = Vec::with_capacity(normalized.len());
                    let mut union_cost = 0.0;
                    for value in &normalized {
                        let mut branch_key = key.clone();
                        branch_key.push(value.clone());
                        union_cost += if index.unique && prefix + 1 == index.keys.len() {
                            unique_probe_cost(rows)
                        } else {
                            probe_cost(
                                rows,
                                equality_prefix_estimate(
                                    rows,
                                    stats,
                                    &index,
                                    &branch_key,
                                    prefix + 1,
                                ),
                            )
                        };
                        branches.push(AccessPlan::Probe {
                            position,
                            columns: branch_columns.clone(),
                            key: branch_key,
                        });
                    }
                    choose(
                        &mut best,
                        union_cost,
                        AccessPlan::Union { branches },
                        Some(index.clone()),
                    );
                    let bounds_short = key.iter().all(inline_range_value)
                        && normalized.iter().all(inline_range_value);
                    if bounds_short {
                        let lower_value = normalized.first().expect("nonempty").clone();
                        let upper_value = normalized.last().expect("nonempty").clone();
                        let estimated_range = range_estimate_rows(
                            rows,
                            stats,
                            &index,
                            &key,
                            prefix,
                            Some((&lower_value, true)),
                            Some((&upper_value, true)),
                        );
                        choose(
                            &mut best,
                            range_cost(rows, estimated_range),
                            AccessPlan::Range {
                                position,
                                columns: index.columns[..prefix].to_vec(),
                                key: key.clone(),
                                range_column: index.columns[prefix].clone(),
                                lower: Some((lower_value, true)),
                                upper: Some((upper_value, true)),
                            },
                            Some(index.clone()),
                        );
                    }
                }
            }
            let lower = term.lower.as_ref().map(|(value, inclusive)| {
                (range_key.collation.normalize(value.clone()), *inclusive)
            });
            let upper = term.upper.as_ref().map(|(value, inclusive)| {
                (range_key.collation.normalize(value.clone()), *inclusive)
            });
            let bounds_short = key.iter().all(inline_range_value)
                && lower.iter().all(|(value, _)| inline_range_value(value))
                && upper.iter().all(|(value, _)| inline_range_value(value));
            if bounds_short && (lower.is_some() || upper.is_some()) {
                let estimated_range = range_estimate_rows(
                    rows,
                    stats,
                    &index,
                    &key,
                    prefix,
                    lower.as_ref().map(|(value, inclusive)| (value, *inclusive)),
                    upper.as_ref().map(|(value, inclusive)| (value, *inclusive)),
                );
                choose(
                    &mut best,
                    range_cost(rows, estimated_range),
                    AccessPlan::Range {
                        position,
                        columns: index.columns[..prefix].to_vec(),
                        key,
                        range_column: index.columns[prefix].clone(),
                        lower,
                        upper,
                    },
                    Some(index),
                );
            }
        }
    }
    match best {
        Some((cost, plan, index)) if cost < scan_cost(rows) => AccessChoice {
            plan,
            index,
            cost,
            estimated_rows: 0.0,
        },
        _ => AccessChoice {
            plan: AccessPlan::Scan,
            index: None,
            cost: scan_cost(rows),
            estimated_rows: 0.0,
        },
    }
}

fn plan_indexes(
    table: &Table,
    labels: &[String],
    allow_unqualified: bool,
    predicate: &Expr,
    bindings: &Bindings<'_>,
    indexes: Vec<IndexInfo>,
    stats: Option<&TableStats>,
) -> AccessChoice {
    if let Some(branches) = or_branches(predicate) {
        let rows = table_rows(stats);
        let mut union = Vec::new();
        let mut cost = 0.0;
        let mut usable = true;
        for branch in branches {
            let mut collector = TermCollector {
                table,
                labels,
                allow_unqualified,
                bindings,
                terms: Vec::new(),
            };
            collector.visit(branch);
            let choice = plan_terms(indexes.clone(), &collector, branch, stats);
            match choice.plan {
                AccessPlan::Scan => {
                    usable = false;
                    break;
                }
                AccessPlan::Union { branches } => {
                    cost += choice.cost;
                    union.extend(branches);
                }
                plan => {
                    cost += choice.cost;
                    union.push(plan);
                }
            }
        }
        if usable && !union.is_empty() && cost < scan_cost(rows) {
            return AccessChoice {
                plan: AccessPlan::Union { branches: union },
                index: None,
                cost,
                estimated_rows: 0.0,
            };
        }
    }
    let mut collector = TermCollector {
        table,
        labels,
        allow_unqualified,
        bindings,
        terms: Vec::new(),
    };
    collector.visit(predicate);
    plan_terms(indexes, &collector, predicate, stats)
}

fn simple_column_name(table: &Table, expr: &Expr) -> Option<String> {
    let Expr::Column { name, .. } = expr else {
        return None;
    };
    table
        .column_index(name)
        .map(|position| table.columns[position].name.to_ascii_lowercase())
}

fn value_in_bounds(term: &Term, value: &Value) -> bool {
    let normalized = term.collation.normalize(value.clone());
    if let Some((lower, inclusive)) = &term.lower {
        let bound = term.collation.normalize(lower.clone());
        let order = normalized.cmp(&bound);
        if order.is_lt() || (order.is_eq() && !*inclusive) {
            return false;
        }
    }
    if let Some((upper, inclusive)) = &term.upper {
        let bound = term.collation.normalize(upper.clone());
        let order = normalized.cmp(&bound);
        if order.is_gt() || (order.is_eq() && !*inclusive) {
            return false;
        }
    }
    true
}

fn term_selectivity(table: &Table, stats: Option<&TableStats>, rows: f64, term: &Term) -> f64 {
    if rows <= 0.0 {
        return 0.0;
    }
    let column = simple_column_name(table, &term.expr);
    let column_stats = column
        .as_deref()
        .and_then(|name| stats::column_stats(stats, name));
    if let Some(value) = &term.equality {
        if !value_in_bounds(term, value) {
            return 0.0;
        }
        let normalized = term.collation.normalize(value.clone());
        if let Some(values) = &term.in_values {
            if !values.contains(&normalized) {
                return 0.0;
            }
        }
        if let Some(column_stats) = column_stats {
            if let Some(matching) = column_stats.equality_rows(&normalized) {
                return (matching / rows).clamp(0.0, 1.0);
            }
        }
        return EQUALITY_SELECTIVITY;
    }
    if let Some(values) = &term.in_values {
        let values: Vec<Value> = values
            .iter()
            .filter(|value| value_in_bounds(term, value))
            .cloned()
            .collect();
        if values.is_empty() {
            return 0.0;
        }
        if let Some(column_stats) = column_stats {
            if let Some(matching) = column_stats.in_rows(&values) {
                return (matching / rows).clamp(0.0, 1.0);
            }
        }
        return ((values.len() as f64) * EQUALITY_SELECTIVITY).min(1.0);
    }
    if term.lower.is_some() || term.upper.is_some() {
        if let Some(column_stats) = column_stats {
            let lower = term
                .lower
                .as_ref()
                .map(|(value, inclusive)| (term.collation.normalize(value.clone()), *inclusive));
            let upper = term
                .upper
                .as_ref()
                .map(|(value, inclusive)| (term.collation.normalize(value.clone()), *inclusive));
            if let Some(matching) = column_stats.range_rows(
                lower.as_ref().map(|(value, inclusive)| (value, *inclusive)),
                upper.as_ref().map(|(value, inclusive)| (value, *inclusive)),
            ) {
                return (matching / rows).clamp(0.0, 1.0);
            }
        }
        return RANGE_SELECTIVITY;
    }
    1.0
}

/// Estimated output rows for a table predicate using sampled column sketches
/// and index-prefix cardinalities. Unsupported expressions keep the previous
/// fixed-selectivity behavior so plans remain conservative without statistics.
pub(crate) fn estimate_rows_with_stats(
    table: &Table,
    labels: &[String],
    allow_unqualified: bool,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
    stats: Option<&TableStats>,
) -> f64 {
    let rows = table_rows(stats);
    let Some(predicate) = predicate else {
        return rows;
    };
    if rows <= 0.0 {
        return 0.0;
    }
    if let Some(branches) = or_branches(predicate) {
        let mut total = 0.0;
        for branch in branches {
            total += estimate_rows_with_stats(
                table,
                labels,
                allow_unqualified,
                Some(branch),
                bindings,
                stats,
            );
        }
        return total.min(rows);
    }
    let mut collector = TermCollector {
        table,
        labels,
        allow_unqualified,
        bindings,
        terms: Vec::new(),
    };
    collector.visit(predicate);
    let mut estimate = rows;
    for term in &collector.terms {
        estimate *= term_selectivity(table, stats, rows, term);
    }
    estimate.clamp(0.0, rows)
}

/// Choose an access path and its index descriptor for one table.
pub(crate) fn plan_access_details(
    catalog: &Catalog,
    table: &Table,
    labels: &[String],
    allow_unqualified: bool,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
) -> AccessChoice {
    let stats = catalog.stats.get(&table.name.to_ascii_lowercase());
    let estimated_rows =
        estimate_rows_with_stats(table, labels, allow_unqualified, predicate, bindings, stats);
    let Some(predicate) = predicate else {
        return AccessChoice {
            plan: AccessPlan::Scan,
            index: None,
            cost: scan_cost(table_rows(stats)),
            estimated_rows,
        };
    };
    let indexes = index_definitions(catalog, table);
    let mut choice = plan_indexes(
        table,
        labels,
        allow_unqualified,
        predicate,
        bindings,
        indexes,
        stats,
    );
    choice.estimated_rows = estimated_rows;
    choice
}

/// Choose an access path for one table under a WHERE/ON predicate.
pub(crate) fn plan_access(
    catalog: &Catalog,
    table: &Table,
    labels: &[String],
    allow_unqualified: bool,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
) -> AccessPlan {
    plan_access_details(
        catalog,
        table,
        labels,
        allow_unqualified,
        predicate,
        bindings,
    )
    .plan
}

/// Choose an access path and descriptor using table-owned indexes only, for
/// resident table maps and streaming cursors.
pub(crate) fn plan_table_indexes_details(
    table: &Table,
    labels: &[String],
    allow_unqualified: bool,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
    stats: Option<&TableStats>,
) -> AccessChoice {
    let estimated_rows =
        estimate_rows_with_stats(table, labels, allow_unqualified, predicate, bindings, stats);
    let Some(predicate) = predicate else {
        return AccessChoice {
            plan: AccessPlan::Scan,
            index: None,
            cost: scan_cost(table_rows(stats)),
            estimated_rows,
        };
    };
    let indexes = table
        .indexes
        .values()
        .map(|index| IndexInfo {
            name: Some(index.name.clone()),
            columns: index.columns.clone(),
            unique: index.unique,
            keys: index.keys.clone(),
            where_clause: index.where_clause.clone(),
        })
        .collect();
    let mut choice = plan_indexes(
        table,
        labels,
        allow_unqualified,
        predicate,
        bindings,
        indexes,
        stats,
    );
    choice.estimated_rows = estimated_rows;
    choice
}

/// Plan using only table-owned indexes (no catalog constraints).
pub(crate) fn plan_table_indexes(
    table: &Table,
    labels: &[String],
    allow_unqualified: bool,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
    stats: Option<&TableStats>,
) -> AccessPlan {
    plan_table_indexes_details(table, labels, allow_unqualified, predicate, bindings, stats).plan
}

/// Compare both driving inputs of a two-table, qualified inner equijoin.
/// Keep outer joins, USING/NATURAL layouts and nontrivial ON expressions
/// in their existing order. The executor restores written column positions.
pub(crate) fn reverse_inner_join(
    catalog: &Catalog,
    from: &crate::ast::TableRef,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
) -> Option<crate::ast::TableRef> {
    let [join] = from.joins.as_slice() else {
        return None;
    };
    let predicate = predicate?;
    let on = join.on.as_ref()?;
    if from.arguments.is_some()
        || join.arguments.is_some()
        || join.kind != crate::ast::JoinKind::Inner
        || join.natural
        || !join.using.is_empty()
        || from.name.eq_ignore_ascii_case(&join.table)
    {
        return None;
    }
    let Expr::Binary {
        left: a,
        op: BinaryOp::Eq,
        right: b,
    } = on
    else {
        return None;
    };
    if ![a.as_ref(), b.as_ref()]
        .iter()
        .all(|e| matches!(e, Expr::Column { table: Some(_), .. }))
    {
        return None;
    }
    let left = catalog.tables.get(&from.name.to_ascii_lowercase())?;
    let right = catalog.tables.get(&join.table.to_ascii_lowercase())?;
    if [&from.name, &join.table]
        .iter()
        .any(|n| catalog.temp.tables.contains_key(&n.to_ascii_lowercase()))
    {
        return None;
    }
    let ll = crate::query::table_label(&from.name, &from.alias);
    let rl = crate::query::table_label(&join.table, &join.alias);
    let driving_cost = |table, label: &String| {
        plan_access_details(
            catalog,
            table,
            std::slice::from_ref(label),
            false,
            Some(predicate),
            bindings,
        )
    };
    let right_plan = driving_cost(right, &rl);
    if matches!(right_plan.plan, AccessPlan::Scan) {
        return None;
    }
    let probe = |outer: &Table, outer_label: &str, inner: &Table, inner_label: &str| {
        let names = crate::exec::column_names(outer_label, &outer.columns);
        let pairs = super::disk_query::join_equality_pairs(on, inner_label, &inner.columns, &names);
        let keys = pairs
            .iter()
            .map(|(name, _)| name.to_ascii_lowercase())
            .collect();
        choose_equality_prefix_plan(catalog, inner, &keys).map(|(_, cost)| cost)
    };
    let reversed = right_plan.cost * (1.0 + probe(right, &rl, left, &ll)?);
    let original = driving_cost(left, &ll).cost
        * (1.0 + probe(left, &ll, right, &rl).unwrap_or_else(|| scan_cost_of(catalog, right)));
    if reversed >= original {
        return None;
    }
    let mut result = from.clone();
    std::mem::swap(&mut result.name, &mut result.joins[0].table);
    std::mem::swap(&mut result.alias, &mut result.joins[0].alias);
    Some(result)
}

/// Choose the longest useful equality prefix and its estimated probe cost.
pub(crate) fn choose_equality_prefix_plan(
    catalog: &Catalog,
    table: &Table,
    available: &BTreeSet<String>,
) -> Option<(Vec<String>, f64)> {
    let stats = catalog.stats.get(&table.name.to_ascii_lowercase());
    let rows = table_rows(stats);
    let mut best: Option<(f64, Vec<String>)> = None;
    for index in index_definitions(catalog, table) {
        if index.keys.is_empty()
            || index.where_clause.is_some()
            || index.keys.iter().any(|key| {
                !key.collation.is_binary() || !matches!(&key.expr, Expr::Column { table: None, .. })
            })
        {
            continue;
        }
        let prefix = index
            .keys
            .iter()
            .take_while(|key| match &key.expr {
                Expr::Column { name, .. } => available.contains(&name.to_ascii_lowercase()),
                _ => false,
            })
            .count();
        if prefix == 0 {
            continue;
        }
        let cost = if index.unique && prefix == index.keys.len() {
            unique_probe_cost(rows)
        } else {
            probe_cost(rows, prefix_rows(rows, stats, &index, prefix))
        };
        if cost >= scan_cost(rows) {
            continue;
        }
        if best.as_ref().is_none_or(|(old, _)| cost < *old) {
            best = Some((cost, index.columns[..prefix].to_vec()));
        }
    }
    best.map(|(cost, columns)| (columns, cost))
}

/// Choose the longest useful equality prefix of an index from plain columns
/// that are all bound by equality terms (used for index joins and DML reuse).
pub(crate) fn choose_equality_prefix(
    catalog: &Catalog,
    table: &Table,
    available: &BTreeSet<String>,
) -> Option<Vec<String>> {
    choose_equality_prefix_plan(catalog, table, available).map(|(columns, _)| columns)
}

/// One planned table step in join execution order.
#[derive(Clone, Debug)]
pub(crate) struct JoinPlanStep {
    /// Declaration index: 0 for the FROM table, `i + 1` for `joins[i]`.
    pub source: usize,
    /// ON conditions that become evaluable when this table is added.
    pub on: Option<Expr>,
    /// Single-table WHERE conditions rechecked when this table is joined.
    pub filter: Option<Expr>,
    /// Estimated cumulative output rows after this step.
    pub estimated_rows: f64,
}

/// Cardinality-aware inner-join order for main-catalog tables.
#[derive(Clone, Debug)]
pub(crate) struct JoinPlan {
    pub steps: Vec<JoinPlanStep>,
}

struct JoinSource<'a> {
    table: &'a Table,
    label: String,
    table_name: String,
    join: Option<&'a crate::ast::Join>,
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

pub(crate) fn conjoin(mut terms: Vec<Expr>) -> Option<Expr> {
    let mut iter = terms.drain(..);
    let mut combined = iter.next()?;
    for term in iter {
        combined = Expr::Binary {
            left: Box::new(combined),
            op: BinaryOp::And,
            right: Box::new(term),
        };
    }
    Some(combined)
}

fn source_for_qualifier(sources: &[JoinSource<'_>], qualifier: &str) -> Option<usize> {
    let mut found = None;
    for (index, source) in sources.iter().enumerate() {
        if source.label.eq_ignore_ascii_case(qualifier)
            || crate::eval::table_label_matches(&source.label, qualifier)
            || crate::eval::table_label_matches(qualifier, &source.label)
            || source.table_name.eq_ignore_ascii_case(qualifier)
            || crate::eval::table_label_matches(&source.table_name, qualifier)
            || crate::eval::table_label_matches(qualifier, &source.table_name)
        {
            if found.is_some() {
                return None;
            }
            found = Some(index);
        }
    }
    found
}

fn expression_sources(expr: &Expr, sources: &[JoinSource<'_>], deps: &mut BTreeSet<usize>) -> bool {
    let mut pending = vec![expr];
    while let Some(expr) = pending.pop() {
        match expr {
            Expr::Column {
                table: Some(qualifier),
                ..
            } => {
                let Some(source) = source_for_qualifier(sources, qualifier) else {
                    return false;
                };
                deps.insert(source);
            }
            Expr::Column { table: None, .. } => return false,
            Expr::ScalarSubquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } => return false,
            other => pending.extend(crate::validate::children(other)),
        }
    }
    true
}

fn left_expr_references_joined(
    expr: &Expr,
    sources: &[JoinSource<'_>],
    joined: &BTreeSet<usize>,
) -> bool {
    let mut deps = BTreeSet::new();
    expression_sources(expr, sources, &mut deps) && deps.iter().any(|dep| joined.contains(dep))
}

fn and_terms<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        and_terms(left, out);
        and_terms(right, out);
    } else {
        out.push(expr);
    }
}

/// Resolve a single-table WHERE term to the sources it references. Qualified
/// columns must name exactly one source and unqualified columns must be unique
/// across the joined tables.
fn expression_source_set(
    expr: &Expr,
    sources: &[JoinSource<'_>],
    deps: &mut BTreeSet<usize>,
) -> bool {
    let mut pending = vec![expr];
    while let Some(expr) = pending.pop() {
        match expr {
            Expr::Column {
                table: Some(qualifier),
                ..
            } => {
                let Some(source) = source_for_qualifier(sources, qualifier) else {
                    return false;
                };
                deps.insert(source);
            }
            Expr::Column { table: None, name } => {
                let mut found = None;
                for (index, source) in sources.iter().enumerate() {
                    if source.table.column_index(name).is_some() {
                        if found.is_some() {
                            return false;
                        }
                        found = Some(index);
                    }
                }
                let Some(source) = found else {
                    return false;
                };
                deps.insert(source);
            }
            Expr::ScalarSubquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } => return false,
            other => pending.extend(crate::validate::children(other)),
        }
    }
    true
}

fn resolve_join_pair(
    expr: &Expr,
    sources: &[JoinSource<'_>],
    joined: &BTreeSet<usize>,
) -> Option<(usize, String)> {
    let expr = match expr {
        Expr::Cast { expr, .. } | Expr::Collate { expr, .. } => expr.as_ref(),
        other => other,
    };
    let Expr::Column { table, name } = expr else {
        return None;
    };
    let mut found = None;
    for &index in joined {
        let source = &sources[index];
        let Some(position) = source.table.column_index(name) else {
            continue;
        };
        if let Some(qualifier) = table {
            if !(source.label.eq_ignore_ascii_case(qualifier)
                || crate::eval::table_label_matches(&source.label, qualifier)
                || crate::eval::table_label_matches(qualifier, &source.label)
                || source.table_name.eq_ignore_ascii_case(qualifier)
                || crate::eval::table_label_matches(&source.table_name, qualifier)
                || crate::eval::table_label_matches(qualifier, &source.table_name))
            {
                continue;
            }
        }
        if found.is_some() {
            return None;
        }
        found = Some((
            index,
            source.table.columns[position].name.to_ascii_lowercase(),
        ));
    }
    found
}

fn score_less(
    rows_a: f64,
    cost_a: f64,
    index_a: usize,
    rows_b: f64,
    cost_b: f64,
    index_b: usize,
) -> bool {
    let rows = rows_a
        .partial_cmp(&rows_b)
        .unwrap_or(std::cmp::Ordering::Equal);
    match rows {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => {
            let cost = cost_a
                .partial_cmp(&cost_b)
                .unwrap_or(std::cmp::Ordering::Equal);
            match cost {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Greater => false,
                std::cmp::Ordering::Equal => index_a < index_b,
            }
        }
    }
}

/// Plan an arbitrary order for an all-inner join over main catalog tables.
/// Returns None for outer/cross joins, lateral tables, CTEs, temporary tables
/// or ambiguous unqualified ON predicates so the existing executor fallback
/// preserves their exact semantics.
pub(crate) fn plan_join_order(
    catalog: &Catalog,
    from: &crate::ast::TableRef,
    where_clause: Option<&Expr>,
    bindings: &Bindings<'_>,
) -> Option<JoinPlan> {
    if from.arguments.is_some() || from.joins.is_empty() {
        return None;
    }
    if from
        .joins
        .iter()
        .any(|join| join.kind != crate::ast::JoinKind::Inner || join.arguments.is_some())
    {
        return None;
    }
    if crate::query::has_local_relation(bindings, &from.name)
        || from
            .joins
            .iter()
            .any(|join| crate::query::has_local_relation(bindings, &join.table))
    {
        return None;
    }
    let base_key = from.name.to_ascii_lowercase();
    if catalog.temp.tables.contains_key(&base_key) {
        return None;
    }
    let base_table = catalog.tables.get(&base_key)?;
    let base_label = crate::query::table_label(&from.name, &from.alias);
    let mut sources = vec![JoinSource {
        table: base_table,
        label: base_label,
        table_name: from.name.clone(),
        join: None,
    }];
    for join in &from.joins {
        let key = join.table.to_ascii_lowercase();
        if catalog.temp.tables.contains_key(&key) {
            return None;
        }
        let table = catalog.tables.get(&key)?;
        sources.push(JoinSource {
            table,
            label: crate::query::table_label(&join.table, &join.alias),
            table_name: join.table.clone(),
            join: Some(join),
        });
    }
    let mut labels = BTreeSet::new();
    if sources
        .iter()
        .any(|source| !labels.insert(source.label.to_ascii_lowercase()))
    {
        return None;
    }
    let mut left_scope = crate::validate::table_scope(sources[0].table, &sources[0].label);
    let mut predicates: Vec<(Expr, BTreeSet<usize>)> = Vec::new();
    for index in 1..sources.len() {
        let join = sources[index].join?;
        let on = crate::validate::join_condition(
            join,
            &left_scope,
            sources[index].table,
            &sources[index].label,
        )
        .ok()?;
        if let Some(on) = on {
            if expr_has_unqualified(&on) {
                return None;
            }
            let mut deps = BTreeSet::new();
            if !expression_sources(&on, &sources, &mut deps) {
                return None;
            }
            predicates.push((on, deps));
        }
        let scope = crate::validate::table_scope(sources[index].table, &sources[index].label);
        left_scope.entries.extend(scope.entries);
    }
    let mut local_ons: Vec<Vec<Expr>> = vec![Vec::new(); sources.len()];
    for (expr, deps) in &predicates {
        if deps.len() == 1 {
            let source = *deps.iter().next().expect("one dependency");
            local_ons[source].push(expr.clone());
        }
    }
    let mut source_filters: Vec<Vec<Expr>> = vec![Vec::new(); sources.len()];
    if let Some(where_clause) = where_clause {
        let mut terms = Vec::new();
        and_terms(where_clause, &mut terms);
        for term in terms {
            let mut deps = BTreeSet::new();
            if expression_source_set(term, &sources, &mut deps) && deps.len() == 1 {
                let source = *deps.iter().next().expect("one dependency");
                source_filters[source].push(term.clone());
            }
        }
    }
    let mut step_filters: Vec<Option<Expr>> = source_filters.into_iter().map(conjoin).collect();
    let mut filtered_rows = Vec::with_capacity(sources.len());
    let mut access_choices = Vec::with_capacity(sources.len());
    for (index, source) in sources.iter().enumerate() {
        let labels = vec![source.label.clone(), source.table_name.clone()];
        let mut terms = Vec::new();
        if let Some(filter) = &step_filters[index] {
            terms.push(filter.clone());
        }
        terms.extend(local_ons[index].iter().cloned());
        let predicate = conjoin(terms);
        let stats = catalog.stats.get(&source.table.name.to_ascii_lowercase());
        let estimated = estimate_rows_with_stats(
            source.table,
            &labels,
            true,
            predicate.as_ref(),
            bindings,
            stats,
        );
        let choice = plan_access_details(
            catalog,
            source.table,
            &labels,
            true,
            predicate.as_ref(),
            bindings,
        );
        filtered_rows.push(estimated);
        access_choices.push(choice);
    }
    let first = (0..sources.len())
        .reduce(|best, candidate| {
            if score_less(
                filtered_rows[candidate],
                access_choices[candidate].cost,
                candidate,
                filtered_rows[best],
                access_choices[best].cost,
                best,
            ) {
                candidate
            } else {
                best
            }
        })
        .expect("at least one join source");
    let mut assigned = vec![false; predicates.len()];
    let mut joined: BTreeSet<usize> = BTreeSet::new();
    let mut remaining: BTreeSet<usize> =
        (0..sources.len()).filter(|index| *index != first).collect();
    let mut left_rows = filtered_rows[first];
    joined.insert(first);
    let mut first_terms = Vec::new();
    for (index, (expr, deps)) in predicates.iter().enumerate() {
        if !assigned[index] && deps.iter().all(|dep| joined.contains(dep)) {
            assigned[index] = true;
            first_terms.push(expr.clone());
        }
    }
    let mut steps = vec![JoinPlanStep {
        source: first,
        on: conjoin(first_terms),
        filter: step_filters[first].take(),
        estimated_rows: left_rows,
    }];
    while !remaining.is_empty() {
        let candidates: Vec<usize> = remaining.iter().copied().collect();
        let mut evaluate: Vec<(usize, Vec<usize>)> = Vec::new();
        for &candidate in &candidates {
            let mut joined_with = joined.clone();
            joined_with.insert(candidate);
            let mut newly = Vec::new();
            for (index, (_, deps)) in predicates.iter().enumerate() {
                if !assigned[index] && deps.iter().all(|dep| joined_with.contains(dep)) {
                    newly.push(index);
                }
            }
            let connected = predicates.iter().any(|(_, deps)| deps.contains(&candidate));
            if !newly.is_empty() || !connected {
                evaluate.push((candidate, newly));
            }
        }
        if evaluate.is_empty() {
            for &candidate in &candidates {
                evaluate.push((candidate, Vec::new()));
            }
        }
        type Candidate = (usize, f64, f64, Vec<usize>, Option<Expr>);
        let mut best: Option<Candidate> = None;
        for (candidate, newly) in evaluate {
            let on = conjoin(
                newly
                    .iter()
                    .map(|index| predicates[*index].0.clone())
                    .collect(),
            );
            let right_rows = filtered_rows[candidate];
            let mut left_names = Vec::new();
            for &index in &joined {
                left_names.extend(crate::exec::column_names(
                    &sources[index].label,
                    &sources[index].table.columns,
                ));
            }
            let pairs = on
                .as_ref()
                .map(|on| {
                    super::disk_query::join_equality_pairs(
                        on,
                        &sources[candidate].label,
                        &sources[candidate].table.columns,
                        &left_names,
                    )
                })
                .unwrap_or_default();
            let mut selectivity = 1.0;
            let mut pair_count = 0usize;
            for (right_column, left_expr) in &pairs {
                if let Some((left_index, left_column)) =
                    resolve_join_pair(left_expr, &sources, &joined)
                {
                    let left_stats = catalog
                        .stats
                        .get(&sources[left_index].table.name.to_ascii_lowercase());
                    let right_stats = catalog
                        .stats
                        .get(&sources[candidate].table.name.to_ascii_lowercase());
                    let pair_selectivity = stats::join_selectivity(
                        left_stats,
                        &left_column,
                        right_stats,
                        right_column,
                    )
                    .unwrap_or(DEFAULT_JOIN_SELECTIVITY);
                    selectivity *= pair_selectivity;
                    pair_count += 1;
                } else if !matches!(
                    left_expr,
                    Expr::Literal(_) | Expr::Parameter(_) | Expr::Unary { .. }
                ) && left_expr_references_joined(left_expr, &sources, &joined)
                {
                    selectivity *= DEFAULT_JOIN_SELECTIVITY;
                    pair_count += 1;
                }
            }
            let output_rows = if pair_count == 0 {
                left_rows * right_rows
            } else {
                left_rows * right_rows * selectivity
            };
            let available: BTreeSet<String> = pairs
                .iter()
                .map(|(column, _)| column.to_ascii_lowercase())
                .collect();
            let access_cost = if available.is_empty() {
                scan_cost_of(catalog, sources[candidate].table)
            } else {
                choose_equality_prefix_plan(catalog, sources[candidate].table, &available)
                    .map(|(_, cost)| cost)
                    .unwrap_or_else(|| scan_cost_of(catalog, sources[candidate].table))
            };
            let replace = best
                .as_ref()
                .is_none_or(|(old_source, old_rows, old_cost, _, _)| {
                    score_less(
                        output_rows,
                        access_cost,
                        candidate,
                        *old_rows,
                        *old_cost,
                        *old_source,
                    )
                });
            if replace {
                best = Some((candidate, output_rows, access_cost, newly, on));
            }
        }
        let (source, output_rows, _, newly, on) = best.expect("remaining source");
        for index in newly {
            assigned[index] = true;
        }
        joined.insert(source);
        remaining.remove(&source);
        left_rows = output_rows;
        steps.push(JoinPlanStep {
            source,
            on,
            filter: step_filters[source].take(),
            estimated_rows: left_rows,
        });
    }
    Some(JoinPlan { steps })
}

thread_local! {
    static ACTUAL_TRACE: RefCell<Option<BTreeMap<String, u64>>> = const { RefCell::new(None) };
}

/// Run a query while recording actual rows emitted by each planned table step.
pub(crate) fn with_actual_trace<R>(run: impl FnOnce() -> R) -> (R, BTreeMap<String, u64>) {
    let previous = ACTUAL_TRACE.with(|slot| slot.borrow_mut().replace(BTreeMap::new()));
    let result = run();
    let trace = ACTUAL_TRACE.with(|slot| {
        let mut current = slot.borrow_mut();
        let trace = current.take().unwrap_or_default();
        *current = previous;
        trace
    });
    (result, trace)
}

/// Record the actual output row count of one table step during EXPLAIN tracing.
pub(crate) fn record_actual(label: &str, rows: u64) {
    ACTUAL_TRACE.with(|slot| {
        if let Some(trace) = slot.borrow_mut().as_mut() {
            trace.insert(label.to_ascii_lowercase(), rows);
        }
    });
}

/// Column names referenced by one single-table SELECT, or `None` when the
/// query shape cannot be answered from an index entry alone.
pub(crate) fn required_columns_for_covering(
    select: &crate::ast::Select,
    table: &Table,
    label: &str,
) -> Option<BTreeSet<String>> {
    required_columns_for_index(select, table, label, select.where_clause.as_ref())
}

fn required_columns_for_index(
    select: &crate::ast::Select,
    table: &Table,
    label: &str,
    predicate: Option<&Expr>,
) -> Option<BTreeSet<String>> {
    let mut required = BTreeSet::new();
    let mut pending: Vec<&Expr> = Vec::new();
    for item in &select.projections {
        match item {
            crate::ast::SelectItem::Star => {
                for column in &table.columns {
                    if !column.hidden {
                        required.insert(column.name.to_ascii_lowercase());
                    }
                }
            }
            crate::ast::SelectItem::QualifiedStar(name) => {
                if !name.eq_ignore_ascii_case(label)
                    && !crate::eval::table_label_matches(label, name)
                    && !crate::eval::table_label_matches(name, label)
                {
                    return None;
                }
                for column in &table.columns {
                    if !column.hidden {
                        required.insert(column.name.to_ascii_lowercase());
                    }
                }
            }
            crate::ast::SelectItem::Expr { expr, .. } => pending.push(expr),
        }
    }
    pending.extend(predicate);
    pending.extend(select.group_by.iter());
    pending.extend(select.having.iter());
    pending.extend(select.order_by.iter().map(|order| &order.expr));
    pending.extend(select.limit.iter());
    pending.extend(select.offset.iter());
    if let Some(from) = &select.from {
        for join in &from.joins {
            pending.extend(join.on.iter());
        }
    }
    while let Some(expr) = pending.pop() {
        match expr {
            Expr::Column {
                table: qualifier,
                name,
            } => {
                if let Some(qualifier) = qualifier {
                    if !qualifier.eq_ignore_ascii_case(label)
                        && !crate::eval::table_label_matches(qualifier, label)
                        && !crate::eval::table_label_matches(label, qualifier)
                    {
                        return None;
                    }
                }
                let position = table.column_index(name)?;
                required.insert(table.columns[position].name.to_ascii_lowercase());
            }
            Expr::ScalarSubquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } => return None,
            Expr::Star => {}
            other => pending.extend(crate::validate::children(other)),
        }
    }
    Some(required)
}

/// Table column positions for an index whose key components are all plain
/// BINARY columns in key order. Expression or collated indexes return `None`.
pub(crate) fn index_plain_columns(index: &IndexInfo, table: &Table) -> Option<Vec<usize>> {
    if index.keys.is_empty() || index.keys.len() != index.columns.len() {
        return None;
    }
    let mut positions = Vec::with_capacity(index.keys.len());
    for key in &index.keys {
        if !key.collation.is_binary() {
            return None;
        }
        let Expr::Column { table: None, name } = &key.expr else {
            return None;
        };
        let position = table.column_index(name)?;
        if !table.columns[position]
            .collation
            .unwrap_or_default()
            .is_binary()
        {
            return None;
        }
        positions.push(position);
    }
    Some(positions)
}

/// Residual query predicate after a partial index predicate is guaranteed by
/// index membership, or `None` when the index cannot serve the query.
fn index_residual_predicate(predicate: Option<&Expr>, index: &IndexInfo) -> Option<Option<Expr>> {
    let Some(index_where) = &index.where_clause else {
        return Some(predicate.cloned());
    };
    let predicate = predicate?;
    if !crate::index::predicate_implies(predicate, index_where) {
        return None;
    }
    let mut query_terms = Vec::new();
    and_terms(predicate, &mut query_terms);
    let mut index_terms = Vec::new();
    and_terms(index_where, &mut index_terms);
    let mut residual = Vec::new();
    for term in query_terms {
        if !index_terms
            .iter()
            .any(|index_term| crate::index::expressions_match(term, index_term))
        {
            residual.push((*term).clone());
        }
    }
    Some(conjoin(residual))
}

fn covering_columns_for_index(
    select: &crate::ast::Select,
    table: &Table,
    label: &str,
    index: &IndexInfo,
) -> Option<(Vec<usize>, Option<Expr>)> {
    let columns = index_plain_columns(index, table)?;
    let residual = index_residual_predicate(select.where_clause.as_ref(), index)?;
    let required = required_columns_for_index(select, table, label, residual.as_ref())?;
    let covered: BTreeSet<String> = columns
        .iter()
        .map(|&position| table.columns[position].name.to_ascii_lowercase())
        .collect();
    if !required.iter().all(|column| covered.contains(column)) {
        return None;
    }
    Some((columns, residual))
}

/// Choose a covering index for one single-table SELECT. A planned probe or
/// range on a covering index keeps its access path; otherwise the first
/// eligible covering index is scanned directly. Partial-index predicates are
/// removed from the residual predicate because every entry satisfies them.
pub(crate) fn covering_choice(
    catalog: &Catalog,
    table: &Table,
    select: &crate::ast::Select,
    label: &str,
    from_name: &str,
    bindings: &Bindings<'_>,
) -> Option<CoveringChoice> {
    let from = select.from.as_ref()?;
    if !from.joins.is_empty() || from.arguments.is_some() {
        return None;
    }
    let labels = [label.to_string(), from_name.to_string()];
    let base = plan_access_details(
        catalog,
        table,
        &labels,
        true,
        select.where_clause.as_ref(),
        bindings,
    );
    let definitions = index_definitions(catalog, table);
    let planned = match &base.plan {
        AccessPlan::Probe { position, .. } | AccessPlan::Range { position, .. } => Some(*position),
        _ => None,
    };
    let planned_candidate = planned.and_then(|position| {
        let index = definitions.get(position)?;
        let (column_positions, residual_where) =
            covering_columns_for_index(select, table, label, index)?;
        Some((position, index, column_positions, residual_where))
    });
    if let Some((position, index, column_positions, residual_where)) = planned_candidate {
        return Some(CoveringChoice {
            position,
            index: index.clone(),
            column_positions,
            access: base.plan,
            residual_where,
            estimated_rows: base.estimated_rows,
        });
    }
    for (position, index) in definitions.iter().enumerate() {
        if let Some((column_positions, residual_where)) =
            covering_columns_for_index(select, table, label, index)
        {
            return Some(CoveringChoice {
                position,
                index: index.clone(),
                column_positions,
                access: AccessPlan::Scan,
                residual_where,
                estimated_rows: base.estimated_rows,
            });
        }
    }
    None
}

/// Whether a simple BINARY-column index can answer this projection without
/// reading the table row. Partial indexes fall back to ordinary probes so the
/// covering reader never has to re-evaluate their predicate.
pub(crate) fn covering_index(
    index: &IndexInfo,
    table: &Table,
    required: &BTreeSet<String>,
) -> bool {
    if index.keys.is_empty()
        || index.keys.len() != index.columns.len()
        || index.where_clause.is_some()
    {
        return false;
    }
    let mut covered = BTreeSet::new();
    for key in &index.keys {
        if !key.collation.is_binary() {
            return false;
        }
        let Expr::Column { table: None, name } = &key.expr else {
            return false;
        };
        let Some(position) = table.column_index(name) else {
            return false;
        };
        let column = &table.columns[position];
        if !column.collation.unwrap_or_default().is_binary() {
            return false;
        }
        covered.insert(column.name.to_ascii_lowercase());
    }
    required.iter().all(|column| covered.contains(column))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::parser::parse_statements;

    fn setup() -> Catalog {
        let mut catalog = Catalog::default();
        for statement in parse_statements(
            "CREATE TABLE t(a INT, b INT, c TEXT); CREATE INDEX ix_ab ON t(a, b); CREATE INDEX ix_c ON t(c);",
        )
        .unwrap()
        {
            crate::exec::execute_stmt(&mut catalog, statement).unwrap();
        }
        catalog
    }

    fn plan(catalog: &Catalog, where_sql: &str) -> AccessPlan {
        let statement = parse_statements(&format!("SELECT * FROM t WHERE {where_sql}"))
            .unwrap()
            .pop()
            .unwrap();
        let crate::ast::Statement::Select(select) = statement else {
            panic!("expected select");
        };
        let table = catalog.get_table("t").unwrap();
        let bindings = Bindings::empty();
        plan_access(
            catalog,
            table,
            &["t".to_string()],
            true,
            select.where_clause.as_ref(),
            &bindings,
        )
    }

    #[test]
    fn planner_prefers_selective_composite_and_range_paths() {
        let catalog = setup();
        assert_eq!(
            plan(&catalog, "a = 1 AND b = 2"),
            AccessPlan::Probe {
                position: 0,
                columns: vec!["a".into(), "b".into()],
                key: vec![Value::Integer(1), Value::Integer(2)],
            }
        );
        assert_eq!(
            plan(&catalog, "a = 1 AND b > 2"),
            AccessPlan::Range {
                position: 0,
                columns: vec!["a".into()],
                key: vec![Value::Integer(1)],
                range_column: "b".into(),
                lower: Some((Value::Integer(2), false)),
                upper: None,
            }
        );
        assert_eq!(
            plan(&catalog, "b BETWEEN 1 AND 3"),
            AccessPlan::Scan,
            "b is not a leading index column"
        );
        assert_eq!(
            plan(&catalog, "c = 'x'"),
            AccessPlan::Probe {
                position: 1,
                columns: vec!["c".into()],
                key: vec![Value::Text("x".into())],
            }
        );
        assert_eq!(
            plan(&catalog, "a IN (1, 2)"),
            AccessPlan::Union {
                branches: vec![
                    AccessPlan::Probe {
                        position: 0,
                        columns: vec!["a".into()],
                        key: vec![Value::Integer(1)],
                    },
                    AccessPlan::Probe {
                        position: 0,
                        columns: vec!["a".into()],
                        key: vec![Value::Integer(2)],
                    },
                ],
            }
        );
        assert_eq!(
            plan(&catalog, "a = 1 OR c = 'x'"),
            AccessPlan::Union {
                branches: vec![
                    AccessPlan::Probe {
                        position: 0,
                        columns: vec!["a".into()],
                        key: vec![Value::Integer(1)],
                    },
                    AccessPlan::Probe {
                        position: 1,
                        columns: vec!["c".into()],
                        key: vec![Value::Text("x".into())],
                    },
                ],
            }
        );
        assert_eq!(plan(&catalog, "a = 1 OR b = 2"), AccessPlan::Scan);
    }

    #[test]
    fn planner_handles_collations_expressions_and_partial_indexes() {
        let mut catalog = Catalog::default();
        for statement in parse_statements(
            "CREATE TABLE t(name TEXT COLLATE NOCASE, v INT);
             CREATE INDEX ix_name ON t(name);
             CREATE INDEX ix_lower ON t(lower(name));
             CREATE INDEX ix_part ON t(v) WHERE v > 0;
             CREATE INDEX ix_expr ON t(v + 1) WHERE v > 0;",
        )
        .unwrap()
        {
            crate::exec::execute_stmt(&mut catalog, statement).unwrap();
        }
        let table = catalog.get_table("t").unwrap();
        let bindings = Bindings::empty();
        let plan = |where_sql: &str| {
            let statement = parse_statements(&format!("SELECT * FROM t WHERE {where_sql}"))
                .unwrap()
                .pop()
                .unwrap();
            let crate::ast::Statement::Select(select) = statement else {
                panic!("expected select");
            };
            plan_access(
                &catalog,
                table,
                &["t".to_string()],
                true,
                select.where_clause.as_ref(),
                &bindings,
            )
        };
        assert_eq!(
            plan("name = 'A'"),
            AccessPlan::Probe {
                position: 2,
                columns: vec!["name".into()],
                key: vec![Value::Text("a".into())],
            }
        );
        assert_eq!(
            plan("name COLLATE BINARY = 'A'"),
            AccessPlan::Scan,
            "a BINARY predicate must not use the NOCASE index"
        );
        assert_eq!(
            plan("name = 'a' COLLATE NOCASE"),
            AccessPlan::Probe {
                position: 2,
                columns: vec!["name".into()],
                key: vec![Value::Text("a".into())],
            }
        );
        assert_eq!(
            plan("lower(name) = 'A'"),
            AccessPlan::Probe {
                position: 1,
                columns: vec!["lower(\"name\")".into()],
                key: vec![Value::Text("A".into())],
            }
        );
        assert_eq!(
            plan("lower(name) COLLATE NOCASE = 'A'"),
            AccessPlan::Scan,
            "collation mismatch must fall back to a scan"
        );
        assert_eq!(
            plan("v > 0"),
            AccessPlan::Range {
                position: 3,
                columns: Vec::new(),
                key: Vec::new(),
                range_column: "v".into(),
                lower: Some((Value::Integer(0), false)),
                upper: None,
            }
        );
        assert_eq!(
            plan("v = 5"),
            AccessPlan::Scan,
            "a partial index predicate must be present in the query"
        );
        assert_eq!(
            plan("v > 0 AND v = 5"),
            AccessPlan::Probe {
                position: 3,
                columns: vec!["v".into()],
                key: vec![Value::Integer(5)],
            }
        );
        assert_eq!(
            plan("v > 0 AND v + 1 >= 10"),
            AccessPlan::Range {
                position: 0,
                columns: Vec::new(),
                key: Vec::new(),
                range_column: "\"v\" + 1".into(),
                lower: Some((Value::Integer(10), true)),
                upper: None,
            }
        );
    }

    #[test]
    fn planner_uses_constraint_backed_keys_and_unique_cost() {
        let mut catalog = Catalog::default();
        for statement in parse_statements("CREATE TABLE u(id INT PRIMARY KEY, name TEXT);").unwrap()
        {
            crate::exec::execute_stmt(&mut catalog, statement).unwrap();
        }
        let table = catalog.get_table("u").unwrap();
        let bindings = Bindings::empty();
        let statement = parse_statements("SELECT * FROM u WHERE id = 7")
            .unwrap()
            .pop()
            .unwrap();
        let crate::ast::Statement::Select(select) = statement else {
            panic!("expected select");
        };
        assert_eq!(
            plan_access(
                &catalog,
                table,
                &["u".into()],
                true,
                select.where_clause.as_ref(),
                &bindings,
            ),
            AccessPlan::Probe {
                position: 0,
                columns: vec!["id".into()],
                key: vec![Value::Integer(7)],
            }
        );
        let mut available = BTreeSet::new();
        available.insert("id".to_string());
        assert_eq!(
            choose_equality_prefix(&catalog, table, &available),
            Some(vec!["id".to_string()])
        );
    }
}
