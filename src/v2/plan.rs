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
use std::collections::BTreeSet;

/// Fixed row estimate used while no table statistics are persisted.
const ESTIMATED_ROWS: f64 = 1024.0;
/// Selectivity assumed for one equality column without persisted statistics.
const EQUALITY_SELECTIVITY: f64 = 0.02;
/// Selectivity assumed for one range bound, applied to the prefix estimate.
const RANGE_SELECTIVITY: f64 = 0.25;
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
    rows.max(1.0).log2() + estimated
}

fn unique_probe_cost(rows: f64) -> f64 {
    rows.max(1.0).log2() + 1.0
}

fn range_cost(rows: f64, estimated_prefix: f64) -> f64 {
    rows.max(1.0).log2() + estimated_prefix * RANGE_SELECTIVITY
}

/// Chosen access path plus the index descriptor and estimated cost.
#[derive(Clone, Debug)]
pub(crate) struct AccessChoice {
    pub plan: AccessPlan,
    pub index: Option<IndexInfo>,
    pub cost: f64,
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
                probe_cost(rows, prefix_rows(rows, stats, &index, prefix))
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
                probe_cost(rows, prefix_rows(rows, stats, &index, prefix)),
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
                            probe_cost(rows, prefix_rows(rows, stats, &index, prefix + 1))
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
                        let lower = normalized.first().expect("nonempty").clone();
                        let upper = normalized.last().expect("nonempty").clone();
                        choose(
                            &mut best,
                            range_cost(rows, prefix_rows(rows, stats, &index, prefix)),
                            AccessPlan::Range {
                                position,
                                columns: index.columns[..prefix].to_vec(),
                                key: key.clone(),
                                range_column: index.columns[prefix].clone(),
                                lower: Some((lower, true)),
                                upper: Some((upper, true)),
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
                choose(
                    &mut best,
                    range_cost(rows, prefix_rows(rows, stats, &index, prefix)),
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
        Some((cost, plan, index)) if cost < scan_cost(rows) => AccessChoice { plan, index, cost },
        _ => AccessChoice {
            plan: AccessPlan::Scan,
            index: None,
            cost: scan_cost(rows),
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
    let Some(predicate) = predicate else {
        return AccessChoice {
            plan: AccessPlan::Scan,
            index: None,
            cost: scan_cost(table_rows(stats)),
        };
    };
    let indexes = index_definitions(catalog, table);
    plan_indexes(
        table,
        labels,
        allow_unqualified,
        predicate,
        bindings,
        indexes,
        stats,
    )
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
    let Some(predicate) = predicate else {
        return AccessChoice {
            plan: AccessPlan::Scan,
            index: None,
            cost: scan_cost(table_rows(stats)),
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
    plan_indexes(
        table,
        labels,
        allow_unqualified,
        predicate,
        bindings,
        indexes,
        stats,
    )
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

/// Column names referenced by one single-table SELECT, or `None` when the
/// query shape cannot be answered from an index entry alone.
pub(crate) fn required_columns_for_covering(
    select: &crate::ast::Select,
    table: &Table,
    label: &str,
) -> Option<BTreeSet<String>> {
    let mut required = BTreeSet::new();
    let mut pending: Vec<&Expr> = Vec::new();
    for item in &select.projections {
        match item {
            crate::ast::SelectItem::Star => {
                for column in &table.columns {
                    required.insert(column.name.to_ascii_lowercase());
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
                    required.insert(column.name.to_ascii_lowercase());
                }
            }
            crate::ast::SelectItem::Expr { expr, .. } => pending.push(expr),
        }
    }
    pending.extend(select.where_clause.iter());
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
