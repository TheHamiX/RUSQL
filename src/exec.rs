//! Statement execution: DDL, DML and the SELECT pipeline.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use crate::ast::*;
use crate::catalog::{resolve_columns, Catalog, IndexDef, Table};
use crate::error::{Error, Result};
use crate::eval::{contains_aggregate, eval_const_int, eval_expr, sql_truthy, Scope};
use crate::validate;
use crate::value::{Row, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    Select {
        columns: Vec<String>,
        rows: Vec<Row>,
    },
    Command {
        tag: String,
        affected: usize,
    },
}

impl QueryResult {
    pub fn command(tag: &str) -> Self {
        QueryResult::Command {
            tag: tag.to_string(),
            affected: 0,
        }
    }
}

pub fn execute_stmt(cat: &mut Catalog, stmt: Statement) -> Result<QueryResult> {
    match stmt {
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
        } => create_table(cat, name, if_not_exists, columns),
        Statement::DropTable { name, if_exists } => drop_table(cat, name, if_exists),
        Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        } => create_index(cat, name, table, columns, unique, if_not_exists),
        Statement::AlterTable { name, action } => crate::schema::alter_table(cat, name, action),
        Statement::DropIndex {
            name,
            table,
            if_exists,
        } => crate::schema::drop_index(cat, name, table, if_exists),
        Statement::Insert {
            table,
            columns,
            rows,
        } => insert_rows(cat, table, columns, rows),
        Statement::Update {
            table,
            assignments,
            where_clause,
        } => update_rows(cat, table, assignments, where_clause),
        Statement::Delete {
            table,
            where_clause,
        } => delete_rows(cat, table, where_clause),
        Statement::Select(select) => select_rows(cat, &select),
        Statement::Begin | Statement::Commit | Statement::Rollback => {
            Err(Error::new("transaction statement handled by the database"))
        }
    }
}

fn create_table(
    cat: &mut Catalog,
    name: String,
    if_not_exists: bool,
    mut columns: Vec<ColumnDef>,
) -> Result<QueryResult> {
    let key = name.to_ascii_lowercase();
    if key.is_empty() {
        return Err(Error::new("table name cannot be empty"));
    }
    if cat.tables.contains_key(&key) {
        if if_not_exists {
            return Ok(QueryResult::command("CREATE TABLE"));
        }
        return Err(Error::new(format!("table '{name}' already exists")));
    }
    if columns.is_empty() {
        return Err(Error::new("a table needs at least one column"));
    }
    let mut seen = BTreeMap::new();
    for c in &mut columns {
        c.name = c.name.to_ascii_lowercase();
        if c.name.is_empty() {
            return Err(Error::new("column name cannot be empty"));
        }
        c.not_null |= c.primary_key;
        if let Some(value) = &c.default {
            let default = value.coerce_to(c.data_type)?;
            if c.not_null && default.is_null() {
                return Err(Error::new("NOT NULL column cannot default to NULL"));
            }
            c.default = Some(default);
        }
        if seen.insert(c.name.clone(), ()).is_some() {
            return Err(Error::new(format!("duplicate column: {}", c.name)));
        }
    }
    if columns.iter().filter(|c| c.primary_key).count() > 1 {
        return Err(Error::new("only one PRIMARY KEY column is supported"));
    }
    let mut table = Table {
        name: key.clone(),
        columns: columns.clone(),
        rows: Vec::new(),
        indexes: BTreeMap::new(),
    };
    for c in columns.iter().filter(|c| c.unique || c.primary_key) {
        let iname = format!("{key}_{}_uniq", c.name);
        table.indexes.insert(
            iname.clone(),
            IndexDef {
                name: iname,
                columns: vec![c.name.clone()],
                unique: true,
                map: BTreeMap::new(),
            },
        );
    }
    cat.tables.insert(key, table);
    Ok(QueryResult::command("CREATE TABLE"))
}

fn drop_table(cat: &mut Catalog, name: String, if_exists: bool) -> Result<QueryResult> {
    let key = name.to_ascii_lowercase();
    if cat.tables.remove(&key).is_none() {
        if if_exists {
            return Ok(QueryResult::command("DROP TABLE"));
        }
        return Err(Error::new(format!("no such table: {name}")));
    }
    Ok(QueryResult::command("DROP TABLE"))
}

fn create_index(
    cat: &mut Catalog,
    name: String,
    table: String,
    columns: Vec<String>,
    unique: bool,
    if_not_exists: bool,
) -> Result<QueryResult> {
    let t = cat.get_table_mut(&table)?;
    let iname = name.to_ascii_lowercase();
    if iname.is_empty() {
        return Err(Error::new("index name cannot be empty"));
    }
    if t.indexes.contains_key(&iname) {
        if if_not_exists {
            return Ok(QueryResult::command("CREATE INDEX"));
        }
        return Err(Error::new(format!("index '{name}' already exists")));
    }
    if columns.is_empty() {
        return Err(Error::new("an index needs at least one column"));
    }
    let col_idxs = resolve_columns(&t.columns, &columns)?;
    if col_idxs.iter().copied().collect::<HashSet<_>>().len() != col_idxs.len() {
        return Err(Error::new("duplicate column in index"));
    }
    let mut map: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
    for (ri, row) in t.rows.iter().enumerate() {
        let key: Vec<Value> = col_idxs.iter().map(|&c| row[c].clone()).collect();
        map.entry(key).or_default().push(ri);
    }
    if unique {
        for (key, positions) in &map {
            if positions.len() > 1 && !key.iter().any(|v| v.is_null()) {
                return Err(Error::new(format!(
                    "cannot create unique index '{name}': duplicate values exist"
                )));
            }
        }
    }
    t.indexes.insert(
        iname.clone(),
        IndexDef {
            name: iname,
            columns,
            unique,
            map,
        },
    );
    Ok(QueryResult::command("CREATE INDEX"))
}

fn insert_rows(
    cat: &mut Catalog,
    table: String,
    columns: Vec<String>,
    value_rows: Vec<Vec<Expr>>,
) -> Result<QueryResult> {
    let t = cat.get_table_mut(&table)?;
    let col_indices: Vec<usize> = if columns.is_empty() {
        (0..t.columns.len()).collect()
    } else {
        let mut out = Vec::new();
        let mut seen = BTreeMap::new();
        for c in &columns {
            let i = t
                .column_index(c)
                .ok_or_else(|| Error::new(format!("no such column: {c}")))?;
            if seen.insert(i, ()).is_some() {
                return Err(Error::new(format!("duplicate column: {c}")));
            }
            out.push(i);
        }
        out
    };

    let empty = Scope::default();
    let mut new_rows = Vec::with_capacity(value_rows.len());
    for exprs in value_rows {
        if exprs.len() != col_indices.len() {
            return Err(Error::new(format!(
                "INSERT has {} values but {} columns",
                exprs.len(),
                col_indices.len()
            )));
        }
        let mut full: Row = t
            .columns
            .iter()
            .map(|c| c.default.clone().unwrap_or(Value::Null))
            .collect();
        for (expr, &ci) in exprs.iter().zip(col_indices.iter()) {
            validate::expression(expr, &empty, false)?;
            let v = eval_expr(expr, &empty, None)?;
            full[ci] = v.coerce_to(t.columns[ci].data_type)?;
        }
        new_rows.push(full);
    }

    let n = new_rows.len();
    t.append_rows(new_rows)?;
    Ok(QueryResult::Command {
        tag: "INSERT".to_string(),
        affected: n,
    })
}

fn update_rows(
    cat: &mut Catalog,
    table: String,
    assignments: Vec<(String, Expr)>,
    where_clause: Option<Expr>,
) -> Result<QueryResult> {
    let t = cat.get_table_mut(&table)?;
    let binding = validate::table_scope(t, &t.name);
    if let Some(expr) = &where_clause {
        validate::expression(expr, &binding, false)?;
    }
    let mut resolved = Vec::with_capacity(assignments.len());
    let mut assigned = HashSet::new();
    for (col, expr) in &assignments {
        let ci = t
            .column_index(col)
            .ok_or_else(|| Error::new(format!("no such column: {col}")))?;
        if !assigned.insert(ci) {
            return Err(Error::new(format!("duplicate assignment: {col}")));
        }
        validate::expression(expr, &binding, false)?;
        resolved.push((ci, expr));
    }
    let label = t.name.clone();
    let positions: Vec<usize> = match lookup_index(t, &label, &where_clause) {
        Some(p) => p.into_iter().filter(|&i| i < t.rows.len()).collect(),
        None => (0..t.rows.len()).collect(),
    };
    let mut updates = Vec::new();
    for ri in positions {
        let row = &t.rows[ri];
        let scope = scope_from_row(&t.name, t, row);
        let keep = match &where_clause {
            Some(e) => sql_truthy(&eval_expr(e, &scope, None)?)?,
            None => true,
        };
        if !keep {
            continue;
        }
        let mut new_row = row.clone();
        for (ci, expr) in &resolved {
            let v = eval_expr(expr, &scope, None)?;
            new_row[*ci] = v.coerce_to(t.columns[*ci].data_type)?;
        }
        updates.push((ri, new_row));
    }
    let affected = updates.len();
    t.apply_updates(updates)?;
    Ok(QueryResult::Command {
        tag: "UPDATE".to_string(),
        affected,
    })
}

fn delete_rows(
    cat: &mut Catalog,
    table: String,
    where_clause: Option<Expr>,
) -> Result<QueryResult> {
    let t = cat.get_table_mut(&table)?;
    let binding = validate::table_scope(t, &t.name);
    if let Some(expr) = &where_clause {
        validate::expression(expr, &binding, false)?;
    }
    let positions =
        lookup_index(t, &t.name, &where_clause).unwrap_or_else(|| (0..t.rows.len()).collect());
    let mut removed = HashSet::new();
    for ri in positions {
        let scope = scope_from_row(&t.name, t, &t.rows[ri]);
        let matched = match &where_clause {
            Some(expr) => sql_truthy(&eval_expr(expr, &scope, None)?)?,
            None => true,
        };
        if matched {
            removed.insert(ri);
        }
    }
    let affected = removed.len();
    t.remove_rows(&removed)?;
    Ok(QueryResult::Command {
        tag: "DELETE".to_string(),
        affected,
    })
}

// ----- SELECT -----

/// One joined row per entry plus the (table, column) layout of the FROM clause.
type Source = (Vec<Scope>, Vec<(String, String)>);

struct Proj {
    expr: Expr,
    name: String,
}

struct OutRow {
    values: Vec<Value>,
    scope: Scope,
    group: Option<Vec<Scope>>,
}

pub(crate) fn select_rows(cat: &Catalog, sel: &Select) -> Result<QueryResult> {
    let binding = validate::source_scope(cat, &sel.from)?;
    validate::select_clauses(sel, &binding)?;
    let layout: Vec<_> = binding
        .entries
        .iter()
        .map(|(t, c, _)| (t.clone(), c.clone()))
        .collect();
    let projections = plan_projections(&sel.projections, &layout)?;
    let names: Vec<String> = projections.iter().map(|p| p.name.clone()).collect();
    let aggregated = !sel.group_by.is_empty()
        || projections.iter().any(|p| contains_aggregate(&p.expr))
        || sel.having.as_ref().is_some_and(contains_aggregate)
        || sel.order_by.iter().any(|o| contains_aggregate(&o.expr));
    if sel.having.is_some() && !aggregated {
        return Err(Error::new("HAVING requires GROUP BY or an aggregate"));
    }
    for p in &projections {
        validate::expression(&p.expr, &binding, true)?;
        if aggregated {
            validate::grouped(&p.expr, &binding, &sel.group_by)?;
        }
    }
    if aggregated {
        if let Some(having) = &sel.having {
            validate::grouped(having, &binding, &sel.group_by)?;
        }
    }
    for ob in &sel.order_by {
        if matches!(&ob.expr, Expr::Literal(Value::Integer(_))) {
            return Err(Error::new(
                "ORDER BY ordinal positions are not supported; use a column or alias",
            ));
        }
        let order_expr = match &ob.expr {
            Expr::Column { table: None, name } => {
                let matches: Vec<_> = projections
                    .iter()
                    .filter(|p| p.name.eq_ignore_ascii_case(name))
                    .collect();
                if matches.len() > 1 {
                    return Err(Error::new(format!("ambiguous ORDER BY alias: {name}")));
                }
                matches.first().map_or(&ob.expr, |p| &p.expr)
            }
            _ => &ob.expr,
        };
        validate::expression(order_expr, &binding, true)?;
        if aggregated {
            validate::grouped(order_expr, &binding, &sel.group_by)?;
        }
    }
    let (scopes, _) = build_initial_source(cat, &sel.from, &sel.where_clause)?;

    let mut filtered = Vec::new();
    for s in scopes {
        let keep = match &sel.where_clause {
            Some(e) => sql_truthy(&eval_expr(e, &s, None)?)?,
            None => true,
        };
        if keep {
            filtered.push(s);
        }
    }

    let mut out: Vec<OutRow> = Vec::new();
    if aggregated {
        let mut groups: BTreeMap<Vec<Value>, Vec<Scope>> = BTreeMap::new();
        if sel.group_by.is_empty() {
            groups.insert(Vec::new(), filtered);
        } else {
            for s in &filtered {
                let mut key = Vec::with_capacity(sel.group_by.len());
                for g in &sel.group_by {
                    key.push(eval_expr(g, s, None)?);
                }
                groups.entry(key).or_default().push(s.clone());
            }
        }
        for (_key, group) in groups {
            let rep = group
                .first()
                .cloned()
                .unwrap_or_else(|| null_scope(&layout));
            if let Some(having) = &sel.having {
                if !sql_truthy(&eval_expr(having, &rep, Some(&group))?)? {
                    continue;
                }
            }
            let mut values = Vec::with_capacity(projections.len());
            for p in &projections {
                values.push(eval_expr(&p.expr, &rep, Some(&group))?);
            }
            out.push(OutRow {
                values,
                scope: rep,
                group: Some(group),
            });
        }
    } else {
        for s in &filtered {
            let mut values = Vec::with_capacity(projections.len());
            for p in &projections {
                values.push(eval_expr(&p.expr, s, None)?);
            }
            out.push(OutRow {
                values,
                scope: s.clone(),
                group: None,
            });
        }
    }

    if sel.distinct {
        let mut seen: HashSet<Vec<Value>> = HashSet::new();
        out.retain(|r| seen.insert(r.values.clone()));
    }

    if !sel.order_by.is_empty() {
        let mut keyed: Vec<(Vec<Value>, OutRow)> = Vec::with_capacity(out.len());
        for r in out {
            let mut keys = Vec::with_capacity(sel.order_by.len());
            for ob in &sel.order_by {
                keys.push(order_value(&ob.expr, &r, &names)?);
            }
            keyed.push((keys, r));
        }
        keyed.sort_by(|a, b| {
            for (i, ob) in sel.order_by.iter().enumerate() {
                let mut ord = a.0[i].cmp(&b.0[i]);
                if ob.desc {
                    ord = ord.reverse();
                }
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
        out = keyed.into_iter().map(|(_, r)| r).collect();
    }

    let offset = match &sel.offset {
        Some(e) => eval_const_int(e)?,
        None => 0,
    };
    let total = out.len();
    let start = offset.min(total);
    let end = match &sel.limit {
        Some(e) => start.saturating_add(eval_const_int(e)?).min(total),
        None => total,
    };
    let rows = out[start..end].iter().map(|r| r.values.clone()).collect();

    Ok(QueryResult::Select {
        columns: names,
        rows,
    })
}

fn order_value(expr: &Expr, row: &OutRow, names: &[String]) -> Result<Value> {
    if let Expr::Column { table: None, name } = expr {
        if let Some(pos) = names.iter().position(|n| n.eq_ignore_ascii_case(name)) {
            return Ok(row.values[pos].clone());
        }
    }
    eval_expr(expr, &row.scope, row.group.as_deref())
}

fn plan_projections(items: &[SelectItem], layout: &[(String, String)]) -> Result<Vec<Proj>> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Star => {
                for (t, c) in layout {
                    out.push(Proj {
                        expr: Expr::Column {
                            table: Some(t.clone()),
                            name: c.clone(),
                        },
                        name: c.clone(),
                    });
                }
            }
            SelectItem::QualifiedStar(t) => {
                let mut found = false;
                for (lt, c) in layout {
                    if lt.eq_ignore_ascii_case(t) {
                        found = true;
                        out.push(Proj {
                            expr: Expr::Column {
                                table: Some(lt.clone()),
                                name: c.clone(),
                            },
                            name: c.clone(),
                        });
                    }
                }
                if !found {
                    return Err(Error::new(format!("no such table: {t}")));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| expr_name(expr));
                out.push(Proj {
                    expr: expr.clone(),
                    name,
                });
            }
        }
    }
    if out.is_empty() {
        return Err(Error::new("SELECT needs at least one output column"));
    }
    Ok(out)
}

fn expr_name(expr: &Expr) -> String {
    match expr {
        Expr::Column { table: None, name } => name.clone(),
        Expr::Column {
            table: Some(t),
            name,
        } => format!("{t}.{name}"),
        Expr::Literal(v) => v.to_display(),
        Expr::Function { name, args, .. } => {
            let inner: Vec<String> = args.iter().map(expr_name).collect();
            format!("{name}({})", inner.join(", "))
        }
        Expr::Star => "*".to_string(),
        _ => "expr".to_string(),
    }
}

fn scope_from_row(label: &str, table: &Table, row: &Row) -> Scope {
    let entries = table
        .columns
        .iter()
        .zip(row.iter())
        .map(|(c, v)| (label.to_string(), c.name.clone(), v.clone()))
        .collect();
    Scope { entries }
}

fn null_scope(layout: &[(String, String)]) -> Scope {
    Scope {
        entries: layout
            .iter()
            .map(|(t, c)| (t.clone(), c.clone(), Value::Null))
            .collect(),
    }
}

/// Prefer an equality index on a single-table query; otherwise full scan.
fn build_initial_source(
    cat: &Catalog,
    from: &Option<TableRef>,
    where_clause: &Option<Expr>,
) -> Result<Source> {
    if let Some(tr) = from {
        if tr.joins.is_empty() {
            let table = cat.get_table(&tr.name)?;
            let label = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
            if let Some(positions) = lookup_index(table, &label, where_clause) {
                return build_source(cat, from, Some(&positions));
            }
        }
    }
    build_source(cat, from, None)
}

/// Candidate lookup only: callers always evaluate the complete predicate.
/// Conjunctions can use composite equality indexes or any usable sub-index;
/// disjunctions use an index only when both branches provide candidates.
fn lookup_index(table: &Table, label: &str, where_clause: &Option<Expr>) -> Option<Vec<usize>> {
    lookup_candidates(table, label, where_clause.as_ref()?)
}

fn equality_terms<'a>(expr: &'a Expr, label: &str, terms: &mut Vec<(&'a str, &'a Value)>) {
    if let Expr::Binary { left, op, right } = expr {
        if *op == BinaryOp::And {
            equality_terms(left, label, terms);
            equality_terms(right, label, terms);
        } else if *op == BinaryOp::Eq {
            let pair = match (left.as_ref(), right.as_ref()) {
                (Expr::Column { table, name }, Expr::Literal(value))
                | (Expr::Literal(value), Expr::Column { table, name }) => {
                    Some((table, name, value))
                }
                _ => None,
            };
            if let Some((hint, name, value)) = pair {
                if hint
                    .as_ref()
                    .is_none_or(|hint| hint.eq_ignore_ascii_case(label))
                {
                    terms.push((name, value));
                }
            }
        }
    }
}

fn lookup_candidates(table: &Table, label: &str, expr: &Expr) -> Option<Vec<usize>> {
    let mut terms = Vec::new();
    equality_terms(expr, label, &mut terms);
    if terms.iter().any(|(_, value)| value.is_null()) {
        return Some(Vec::new());
    }
    let mut best: Option<Vec<usize>> = None;
    for idx in table.indexes.values() {
        if idx.columns.is_empty() {
            continue;
        }
        let key: Option<Vec<Value>> = idx
            .columns
            .iter()
            .map(|column| {
                terms
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(column))
                    .map(|(_, v)| (*v).clone())
            })
            .collect();
        if let Some(key) = key {
            let mut positions = idx.map.get(&key).cloned().unwrap_or_default();
            positions.sort_unstable();
            positions.dedup();
            if best.as_ref().is_none_or(|old| positions.len() < old.len()) {
                best = Some(positions);
            }
        }
    }
    if best.is_some() {
        return best;
    }
    if let Expr::Binary { left, op, right } = expr {
        match op {
            BinaryOp::And => match (
                lookup_candidates(table, label, left),
                lookup_candidates(table, label, right),
            ) {
                (Some(a), Some(b)) => Some(if a.len() <= b.len() { a } else { b }),
                (Some(a), None) | (None, Some(a)) => Some(a),
                _ => None,
            },
            BinaryOp::Or => {
                let mut positions = lookup_candidates(table, label, left)?;
                positions.extend(lookup_candidates(table, label, right)?);
                positions.sort_unstable();
                positions.dedup();
                Some(positions)
            }
            _ => None,
        }
    } else {
        None
    }
}

fn build_source(
    cat: &Catalog,
    from: &Option<TableRef>,
    positions: Option<&[usize]>,
) -> Result<Source> {
    let tr = match from {
        Some(tr) => tr,
        None => return Ok((vec![Scope::default()], Vec::new())),
    };
    let base = cat.get_table(&tr.name)?;
    let base_label = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
    let mut layout: Vec<(String, String)> = base
        .columns
        .iter()
        .map(|c| (base_label.clone(), c.name.clone()))
        .collect();
    let mut scopes: Vec<Scope> = match positions {
        Some(p) => p
            .iter()
            .filter(|&&i| i < base.rows.len())
            .map(|&i| scope_from_row(&base_label, base, &base.rows[i]))
            .collect(),
        None => base
            .rows
            .iter()
            .map(|row| scope_from_row(&base_label, base, row))
            .collect(),
    };

    for join in &tr.joins {
        let right = cat.get_table(&join.table)?;
        let rlabel = join.alias.clone().unwrap_or_else(|| join.table.clone());
        for c in &right.columns {
            layout.push((rlabel.clone(), c.name.clone()));
        }
        let mut next = Vec::new();
        for left in &scopes {
            let mut matched = false;
            for rrow in &right.rows {
                let mut combined = left.clone();
                for (c, v) in right.columns.iter().zip(rrow.iter()) {
                    combined
                        .entries
                        .push((rlabel.clone(), c.name.clone(), v.clone()));
                }
                let keep = match &join.on {
                    Some(e) => sql_truthy(&eval_expr(e, &combined, None)?)?,
                    None => true,
                };
                if keep {
                    next.push(combined);
                    matched = true;
                }
            }
            if !matched && join.kind == JoinKind::Left {
                let mut combined = left.clone();
                for c in &right.columns {
                    combined
                        .entries
                        .push((rlabel.clone(), c.name.clone(), Value::Null));
                }
                next.push(combined);
            }
        }
        scopes = next;
    }

    Ok((scopes, layout))
}
