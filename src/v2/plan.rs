//! Cost-based access-path choice for disk table reads.
//!
//! The planner reads top-level AND predicates, matches equality and range
//! terms against declared and constraint-backed indexes, estimates candidate
//! cost from fixed selectivity factors (no persisted ANALYZE statistics exist
//! yet), and returns one access path. The executor always rechecks the full
//! predicate, so candidate scans may return extra rows but never miss a match.
use crate::ast::{BinaryOp, ColumnDef, Expr, TableConstraint, UnaryOp};
use crate::catalog::{Catalog, Table};
use crate::params::Bindings;
use crate::Value;
use std::collections::BTreeSet;

/// Fixed row estimate used while no table statistics are persisted.
const ESTIMATED_ROWS: f64 = 1024.0;
/// Selectivity assumed for one equality column.
const EQUALITY_SELECTIVITY: f64 = 0.02;
/// Selectivity assumed for one range bound.
const RANGE_SELECTIVITY: f64 = 0.25;
/// Index key components with a larger encoded size are stored as fixed-size
/// digests, so range bounds on such values cannot use an ordered index scan.
pub(crate) const INLINE_KEY_BYTES: usize = 32;

fn inline_range_value(value: &Value) -> bool {
    value.encode().len() <= INLINE_KEY_BYTES
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AccessPlan {
    /// Full table scan.
    Scan,
    /// Equality probe on a leading prefix of an index's columns.
    Probe {
        columns: Vec<String>,
        key: Vec<Value>,
    },
    /// Equality on a leading prefix plus bounds on the next index column.
    Range {
        columns: Vec<String>,
        key: Vec<Value>,
        range_column: String,
        lower: Option<(Value, bool)>,
        upper: Option<(Value, bool)>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct IndexInfo {
    pub columns: Vec<String>,
    pub unique: bool,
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

/// Every index the disk store maintains for a table: declared indexes plus
/// PRIMARY KEY / UNIQUE constraints, in the same order disk writes use.
pub(crate) fn index_definitions(catalog: &Catalog, table: &Table) -> Vec<IndexInfo> {
    let mut out: Vec<IndexInfo> = table
        .indexes
        .values()
        .map(|index| IndexInfo {
            columns: index.columns.clone(),
            unique: index.unique,
        })
        .collect();
    for constraint in catalog
        .constraints
        .get(&table.name.to_ascii_lowercase())
        .into_iter()
        .flatten()
    {
        if let TableConstraint::PrimaryKey { columns } | TableConstraint::Unique { columns } =
            unwrap_constraint(constraint)
        {
            if !out
                .iter()
                .any(|existing| columns_eq(&existing.columns, columns))
            {
                out.push(IndexInfo {
                    columns: columns.clone(),
                    unique: true,
                });
            }
        }
    }
    out
}

fn columns_eq(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

#[derive(Default)]
struct ColumnTerms {
    equality: Option<Value>,
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
}

fn constant(expr: &Expr, bindings: &Bindings<'_>) -> Option<Value> {
    match expr {
        Expr::Literal(value) => Some(value.clone()),
        Expr::Parameter(parameter) => bindings.get(parameter.slot).ok().cloned(),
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

struct TermCollector<'a> {
    columns: &'a [ColumnDef],
    labels: &'a [String],
    allow_unqualified: bool,
    bindings: &'a Bindings<'a>,
    terms: std::collections::BTreeMap<String, ColumnTerms>,
}

impl TermCollector<'_> {
    fn column(&self, expr: &Expr) -> Option<String> {
        let Expr::Column { table, name } = expr else {
            return None;
        };
        let known = self
            .columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case(name));
        if !known {
            return None;
        }
        match table {
            Some(label) => {
                if self
                    .labels
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(label))
                {
                    Some(name.to_ascii_lowercase())
                } else {
                    None
                }
            }
            None if self.allow_unqualified => Some(name.to_ascii_lowercase()),
            None => None,
        }
    }

    fn term(&mut self, column: String) -> &mut ColumnTerms {
        self.terms.entry(column).or_default()
    }

    fn add_lower(&mut self, column: String, value: Value, inclusive: bool) {
        if value.is_null() {
            return;
        }
        let term = self.term(column);
        let replace = match &term.lower {
            None => true,
            Some((old, old_inclusive)) => match value.cmp(old) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Equal => *old_inclusive && !inclusive,
                std::cmp::Ordering::Less => false,
            },
        };
        if replace {
            term.lower = Some((value, inclusive));
        }
    }

    fn add_upper(&mut self, column: String, value: Value, inclusive: bool) {
        if value.is_null() {
            return;
        }
        let term = self.term(column);
        let replace = match &term.upper {
            None => true,
            Some((old, old_inclusive)) => match value.cmp(old) {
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
        let Expr::Binary { left, op, right } = expr else {
            if let Expr::Between {
                expr,
                low,
                high,
                negated: false,
            } = expr
            {
                if let (Some(column), Some(low_value), Some(high_value)) = (
                    self.column(expr),
                    constant(low, self.bindings),
                    constant(high, self.bindings),
                ) {
                    self.add_lower(column.clone(), low_value, true);
                    self.add_upper(column, high_value, true);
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
        let flipped = match op {
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::LtEq => BinaryOp::GtEq,
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::GtEq => BinaryOp::LtEq,
            other => *other,
        };
        let pair = match (self.column(left), self.column(right)) {
            (Some(column), None) => Some((column, *op, constant(right, self.bindings))),
            (None, Some(column)) => Some((column, flipped, constant(left, self.bindings))),
            _ => None,
        };
        let Some((column, op, value)) = pair else {
            return;
        };
        let Some(value) = value else {
            return;
        };
        match op {
            BinaryOp::Eq => {
                if !value.is_null() {
                    let term = self.term(column);
                    if term.equality.is_none() {
                        term.equality = Some(value);
                    }
                }
            }
            BinaryOp::Lt => self.add_upper(column, value, false),
            BinaryOp::LtEq => self.add_upper(column, value, true),
            BinaryOp::Gt => self.add_lower(column, value, false),
            BinaryOp::GtEq => self.add_lower(column, value, true),
            _ => {}
        }
    }
}

fn scan_cost() -> f64 {
    ESTIMATED_ROWS
}

fn probe_cost(columns: usize) -> f64 {
    ESTIMATED_ROWS.log2() + ESTIMATED_ROWS * EQUALITY_SELECTIVITY.powi(columns as i32)
}

fn unique_probe_cost() -> f64 {
    ESTIMATED_ROWS.log2() + 1.0
}

fn range_cost(equalities: usize) -> f64 {
    ESTIMATED_ROWS.log2()
        + ESTIMATED_ROWS * EQUALITY_SELECTIVITY.powi(equalities as i32) * RANGE_SELECTIVITY
}

fn choose(best: &mut Option<(f64, AccessPlan)>, cost: f64, plan: AccessPlan) {
    if best.as_ref().is_none_or(|(old, _)| cost < *old) {
        *best = Some((cost, plan));
    }
}

fn plan_terms(
    catalog: &Catalog,
    table: &Table,
    terms: &std::collections::BTreeMap<String, ColumnTerms>,
) -> AccessPlan {
    let mut best: Option<(f64, AccessPlan)> = None;
    for index in index_definitions(catalog, table) {
        if index.columns.is_empty() {
            continue;
        }
        let mut key = Vec::new();
        for column in &index.columns {
            match terms
                .get(&column.to_ascii_lowercase())
                .and_then(|term| term.equality.clone())
            {
                Some(value) => key.push(value),
                None => break,
            }
        }
        let prefix = key.len();
        if prefix == index.columns.len() {
            let cost = if index.unique {
                unique_probe_cost()
            } else {
                probe_cost(prefix)
            };
            choose(
                &mut best,
                cost,
                AccessPlan::Probe {
                    columns: index.columns[..prefix].to_vec(),
                    key,
                },
            );
            continue;
        }
        if prefix > 0 {
            choose(
                &mut best,
                probe_cost(prefix),
                AccessPlan::Probe {
                    columns: index.columns[..prefix].to_vec(),
                    key: key.clone(),
                },
            );
        }
        let range_column = &index.columns[prefix];
        if let Some(term) = terms.get(&range_column.to_ascii_lowercase()) {
            let bounds_short = key.iter().all(inline_range_value)
                && term
                    .lower
                    .iter()
                    .all(|(value, _)| inline_range_value(value))
                && term
                    .upper
                    .iter()
                    .all(|(value, _)| inline_range_value(value));
            if bounds_short && (term.lower.is_some() || term.upper.is_some()) {
                choose(
                    &mut best,
                    range_cost(prefix),
                    AccessPlan::Range {
                        columns: index.columns[..prefix].to_vec(),
                        key,
                        range_column: range_column.clone(),
                        lower: term.lower.clone(),
                        upper: term.upper.clone(),
                    },
                );
            }
        }
    }
    match best {
        Some((cost, plan)) if cost < scan_cost() => plan,
        _ => AccessPlan::Scan,
    }
}

/// Choose an access path for one table under a WHERE/ON predicate.
///
/// `labels` are the qualified names that may precede a column (alias and table
/// name). `allow_unqualified` must be false when another source could own the
/// same unqualified column name.
pub(crate) fn plan_access(
    catalog: &Catalog,
    table: &Table,
    labels: &[String],
    allow_unqualified: bool,
    predicate: Option<&Expr>,
    bindings: &Bindings<'_>,
) -> AccessPlan {
    let Some(predicate) = predicate else {
        return AccessPlan::Scan;
    };
    let mut collector = TermCollector {
        columns: &table.columns,
        labels,
        allow_unqualified,
        bindings,
        terms: std::collections::BTreeMap::new(),
    };
    collector.visit(predicate);
    plan_terms(catalog, table, &collector.terms)
}

/// Choose the longest useful equality prefix of an index from columns that
/// are all bound by equality terms (used for index joins and DML reuse).
pub(crate) fn choose_equality_prefix(
    catalog: &Catalog,
    table: &Table,
    available: &BTreeSet<String>,
) -> Option<Vec<String>> {
    let mut best: Option<(f64, Vec<String>)> = None;
    for index in index_definitions(catalog, table) {
        if index.columns.is_empty() {
            continue;
        }
        let prefix = index
            .columns
            .iter()
            .take_while(|column| available.contains(&column.to_ascii_lowercase()))
            .count();
        if prefix == 0 {
            continue;
        }
        let cost = if index.unique && prefix == index.columns.len() {
            unique_probe_cost()
        } else {
            probe_cost(prefix)
        };
        if cost >= scan_cost() {
            continue;
        }
        if best.as_ref().is_none_or(|(old, _)| cost < *old) {
            best = Some((cost, index.columns[..prefix].to_vec()));
        }
    }
    best.map(|(_, columns)| columns)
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
                columns: vec!["a".into(), "b".into()],
                key: vec![Value::Integer(1), Value::Integer(2)],
            }
        );
        assert_eq!(
            plan(&catalog, "a = 1 AND b > 2"),
            AccessPlan::Range {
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
                columns: vec!["c".into()],
                key: vec![Value::Text("x".into())],
            }
        );
        assert_eq!(plan(&catalog, "a IN (1, 2)"), AccessPlan::Scan);
        assert_eq!(plan(&catalog, "a = 1 OR b = 2"), AccessPlan::Scan);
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
