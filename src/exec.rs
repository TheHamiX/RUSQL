//! Statement execution: DDL, DML and the SELECT pipeline.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::rc::Rc;

use crate::ast::ColumnDef;
use crate::ast::*;
use crate::catalog::{resolve_columns, Catalog, IndexDef, Table};
use crate::error::{Error, Result};
use crate::eval::{contains_aggregate, eval_const_int_bound, eval_expr_bound, sql_truthy, Scope};
use crate::params::Bindings;
use crate::query_limits::{QueryBudget, QueryLimits};
use crate::topk::ordered_limit;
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
    let control = crate::execution::ExecutionControl::new(
        crate::ExecutionLimits::default(),
        crate::CancellationToken::new(),
    );
    let empty = Bindings::empty();
    let bindings = Bindings::Controlled {
        bindings: &empty,
        control: &control,
    };
    execute_stmt_bound(cat, &stmt, &bindings, QueryLimits::default())
}
pub(crate) fn execute_stmt_bound(
    cat: &mut Catalog,
    stmt: &Statement,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
) -> Result<QueryResult> {
    crate::params::preflight(stmt, bindings)?;
    bindings.step(0)?;
    if crate::query::is_read(stmt) {
        return crate::query::execute(cat, stmt, bindings, query_limits);
    }
    if let Statement::With { ctes, body } = stmt {
        let mut staged = cat.clone();
        let result = crate::query::with_definitions(cat, ctes, bindings, query_limits, |bound| {
            execute_stmt_bound(&mut staged, body, bound, query_limits)
        })?;
        *cat = staged;
        return Ok(result);
    }
    if !cat.constraints.is_empty()
        || matches!(
            stmt,
            Statement::CreateConstrainedTable { .. } | Statement::AlterTable { .. }
        )
        || crate::query::contains_subquery(stmt)
    {
        let mut staged = cat.clone();
        let result = crate::query::with_catalog(cat, bindings, query_limits, |bound| {
            execute_raw(&mut staged, stmt, bound, query_limits)
        })?;
        if matches!(
            stmt,
            Statement::Insert { .. }
                | Statement::InsertSelect { .. }
                | Statement::Update { .. }
                | Statement::Delete { .. }
        ) {
            crate::constraints::apply_references_bound(cat, &mut staged, bindings)?;
        }
        crate::constraints::validate_local_bound(&staged, bindings)?;
        if !bindings.defer_constraints() {
            crate::constraints::validate_catalog_bound(&staged, bindings)?;
        }
        *cat = staged;
        return Ok(result);
    }
    execute_raw(cat, stmt, bindings, query_limits)
}

fn execute_raw(
    cat: &mut Catalog,
    stmt: &Statement,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
) -> Result<QueryResult> {
    match stmt {
        Statement::CreateConstrainedTable {
            name,
            if_not_exists,
            columns,
            constraints,
        } => crate::constraints::create_table(cat, name, *if_not_exists, columns, constraints),
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
        } => create_table(cat, name.clone(), *if_not_exists, columns.clone()),
        Statement::DropTable { name, if_exists } => drop_table(cat, name.clone(), *if_exists),
        Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        } => create_index(
            cat,
            name.clone(),
            table.clone(),
            columns.clone(),
            *unique,
            *if_not_exists,
            bindings,
        ),
        Statement::AlterTable { name, action } => {
            crate::schema::alter_table(cat, name.clone(), action.clone())
        }
        Statement::DropIndex {
            name,
            table,
            if_exists,
        } => crate::schema::drop_index(cat, name.clone(), table.clone(), *if_exists),
        Statement::Insert {
            table,
            columns,
            rows,
        } => insert_rows(cat, table, columns, rows, bindings),
        Statement::InsertSelect {
            table,
            columns,
            query,
        } => {
            let statement =
                crate::query::insert_statement(cat, table, columns, query, bindings, query_limits)?;
            let Statement::Insert { rows, .. } = statement else {
                unreachable!()
            };
            insert_rows(cat, table, columns, &rows, bindings)
        }
        Statement::Update {
            table,
            assignments,
            where_clause,
        } => update_rows(cat, table, assignments, where_clause, bindings),
        Statement::Delete {
            table,
            where_clause,
        } => delete_rows(cat, table, where_clause, bindings),
        Statement::Select(_)
        | Statement::CompoundSelect(_)
        | Statement::With { .. }
        | Statement::Derived(_) => crate::query::execute(cat, stmt, bindings, query_limits),
        Statement::Begin | Statement::Commit | Statement::Rollback => {
            Err(Error::new("transaction statement handled by the database"))
        }
    }
}

pub(crate) fn create_table(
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
    if cat.tables.contains_key(&key) {
        crate::constraints::guard_drop_table(cat, &key)?;
    }
    if cat.tables.remove(&key).is_none() {
        if if_exists {
            return Ok(QueryResult::command("DROP TABLE"));
        }
        return Err(Error::new(format!("no such table: {name}")));
    }
    cat.constraints.remove(&key);
    Ok(QueryResult::command("DROP TABLE"))
}

fn create_index(
    cat: &mut Catalog,
    name: String,
    table: String,
    columns: Vec<String>,
    unique: bool,
    if_not_exists: bool,
    bindings: &Bindings<'_>,
) -> Result<QueryResult> {
    let t = cat.get_table_mut(&table)?;
    let iname = name.to_ascii_lowercase();
    if iname.is_empty() {
        return Err(Error::new("index name cannot be empty"));
    }
    if t.indexes
        .keys()
        .any(|existing| existing.eq_ignore_ascii_case(&iname))
    {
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
        bindings.step(1)?;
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
    table: &str,
    columns: &[String],
    value_rows: &[Vec<Expr>],
    bindings: &Bindings<'_>,
) -> Result<QueryResult> {
    let t = cat.get_table_mut(table)?;
    let col_indices: Vec<usize> = if columns.is_empty() {
        (0..t.columns.len()).collect()
    } else {
        let mut out = Vec::new();
        let mut seen = BTreeMap::new();
        for c in columns {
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
        bindings.step(1)?;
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
            validate::expression(expr, &empty, false, bindings)?;
            let v = eval_expr_bound(expr, &empty, None, bindings)?;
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
    table: &str,
    assignments: &[(String, Expr)],
    where_clause: &Option<Expr>,
    bindings: &Bindings<'_>,
) -> Result<QueryResult> {
    let t = cat.get_table_mut(table)?;
    let binding = validate::table_scope(t, &t.name);
    if let Some(expr) = &where_clause {
        validate::expression(expr, &binding, false, bindings)?;
    }
    let mut resolved = Vec::with_capacity(assignments.len());
    let mut assigned = HashSet::new();
    for (col, expr) in assignments {
        let ci = t
            .column_index(col)
            .ok_or_else(|| Error::new(format!("no such column: {col}")))?;
        if !assigned.insert(ci) {
            return Err(Error::new(format!("duplicate assignment: {col}")));
        }
        validate::expression(expr, &binding, false, bindings)?;
        resolved.push((ci, expr));
    }
    let label = t.name.clone();
    let names = column_names(&label, &t.columns);
    let positions: Vec<usize> = match lookup_index(t, &label, where_clause, bindings) {
        Some(p) => p.into_iter().filter(|&i| i < t.rows.len()).collect(),
        None => (0..t.rows.len()).collect(),
    };
    let mut updates = Vec::new();
    for ri in positions {
        bindings.step(1)?;
        let row = &t.rows[ri];
        let scope = scope_from_row(&names, row);
        let keep = match &where_clause {
            Some(e) => sql_truthy(&eval_expr_bound(e, &scope, None, bindings)?)?,
            None => true,
        };
        if !keep {
            continue;
        }
        let mut new_row = row.clone();
        for (ci, expr) in &resolved {
            let v = eval_expr_bound(expr, &scope, None, bindings)?;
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
    table: &str,
    where_clause: &Option<Expr>,
    bindings: &Bindings<'_>,
) -> Result<QueryResult> {
    let t = cat.get_table_mut(table)?;
    let binding = validate::table_scope(t, &t.name);
    if let Some(expr) = &where_clause {
        validate::expression(expr, &binding, false, bindings)?;
    }
    let names = column_names(&t.name, &t.columns);
    let positions = lookup_index(t, &t.name, where_clause, bindings)
        .unwrap_or_else(|| (0..t.rows.len()).collect());
    let mut removed = HashSet::new();
    for ri in positions {
        bindings.step(1)?;
        let scope = scope_from_row(&names, &t.rows[ri]);
        let matched = match &where_clause {
            Some(expr) => sql_truthy(&eval_expr_bound(expr, &scope, None, bindings)?)?,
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

pub(crate) struct Proj<'a> {
    pub(crate) expr: Cow<'a, Expr>,
    name: String,
}

struct OutRow {
    values: Vec<Value>,
    scope: Scope,
    group: Option<Vec<Scope>>,
}

pub(crate) fn select_rows(
    cat: &Catalog,
    sel: &Select,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
) -> Result<QueryResult> {
    let plan = plan_select(cat, sel, bindings)?;
    run_select(cat, sel, plan, bindings, query_limits)
}

pub(crate) struct SelectPlan<'a> {
    pub(crate) projections: Vec<Proj<'a>>,
    pub(crate) names: Vec<String>,
    pub(crate) aggregated: bool,
    layout: Vec<(String, String)>,
}

pub(crate) fn plan_select<'a>(
    cat: &Catalog,
    sel: &'a Select,
    bindings: &Bindings<'_>,
) -> Result<SelectPlan<'a>> {
    let binding = validate::source_scope(cat, &sel.from, bindings)?;
    validate::select_clauses(sel, &binding, bindings)?;
    let layout: Vec<_> = binding
        .entries
        .iter()
        .map(|(t, c, _)| (t.to_string(), c.to_string()))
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
        validate::expression(&p.expr, &binding, true, bindings)?;
        if aggregated {
            validate::grouped(&p.expr, &binding, &sel.group_by, bindings)?;
        }
    }
    if aggregated {
        if let Some(having) = &sel.having {
            validate::grouped(having, &binding, &sel.group_by, bindings)?;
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
                let mut matches = projections
                    .iter()
                    .filter(|p| p.name.eq_ignore_ascii_case(name));
                match matches.next() {
                    // Repeating one expression under one name yields the same
                    // values, so it is not an ambiguous reference. Resolving
                    // unqualified names first also unifies `a` with `t.a`.
                    Some(first)
                        if matches.all(|p| {
                            validate::same_expression(
                                p.expr.as_ref(),
                                first.expr.as_ref(),
                                &binding,
                            )
                        }) =>
                    {
                        first.expr.as_ref()
                    }
                    Some(_) => {
                        return Err(Error::new(format!("ambiguous ORDER BY alias: {name}")));
                    }
                    None => &ob.expr,
                }
            }
            _ => &ob.expr,
        };
        validate::expression(order_expr, &binding, true, bindings)?;
        if aggregated {
            validate::grouped(order_expr, &binding, &sel.group_by, bindings)?;
        }
        // DISTINCT keeps one representative row per value, so ordering by an
        // expression outside the result set would silently depend on which
        // duplicate arrived first (and therefore on the chosen scan path).
        if sel.distinct
            && !projections
                .iter()
                .any(|p| validate::same_expression(order_expr, &p.expr, &binding))
        {
            return Err(Error::new(
                "ORDER BY expressions must appear in the select list when DISTINCT is used",
            ));
        }
    }
    Ok(SelectPlan {
        projections,
        names,
        aggregated,
        layout,
    })
}

pub(crate) fn run_select(
    cat: &Catalog,
    sel: &Select,
    plan: SelectPlan<'_>,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
) -> Result<QueryResult> {
    let SelectPlan {
        projections,
        names,
        aggregated,
        layout,
    } = plan;
    let execution = bindings.execution_limits();
    let mut output_bytes = 0;
    let mut budget = QueryBudget::new(query_limits);
    let (scopes, _) =
        build_initial_source(cat, &sel.from, &sel.where_clause, bindings, &mut budget)?;

    let mut filtered = Vec::new();
    for s in scopes {
        bindings.step(1)?;
        let keep = match &sel.where_clause {
            Some(e) => sql_truthy(&eval_expr_bound(e, &s, None, bindings)?)?,
            None => true,
        };
        if keep {
            filtered.push(s);
        }
    }

    let mut out: Vec<OutRow> = Vec::new();
    if aggregated {
        let mut groups: BTreeMap<Vec<Value>, Vec<Scope>> = BTreeMap::new();
        let mut group_key_bytes = 0;
        if sel.group_by.is_empty() {
            groups.insert(Vec::new(), filtered);
        } else {
            // Move each filtered scope into its group instead of cloning it;
            // `filtered` is not used afterwards in the aggregated branch.
            for s in filtered {
                let mut key = Vec::with_capacity(sel.group_by.len());
                for g in &sel.group_by {
                    key.push(eval_expr_bound(g, &s, None, bindings)?);
                }
                if !groups.contains_key(&key) {
                    execution.check_rows(groups.len().saturating_add(1), "group")?;
                    execution.charge_bytes(&mut group_key_bytes, row_bytes(&key), "group key")?;
                }
                groups.entry(key).or_default().push(s);
            }
        }
        for (_key, group) in groups {
            let rep = group
                .first()
                .cloned()
                .unwrap_or_else(|| null_scope(&layout));
            if let Some(having) = &sel.having {
                if !sql_truthy(&eval_expr_bound(having, &rep, Some(&group), bindings)?)? {
                    continue;
                }
            }
            let mut values = Vec::with_capacity(projections.len());
            for p in &projections {
                values.push(eval_expr_bound(&p.expr, &rep, Some(&group), bindings)?);
            }
            execution.check_rows(out.len().saturating_add(1), "output")?;
            execution.charge_bytes(&mut output_bytes, row_bytes(&values), "output")?;
            out.push(OutRow {
                values,
                scope: rep,
                group: Some(group),
            });
        }
    } else {
        // The row scope is only needed for ORDER BY here, so move it into the
        // output row instead of copying every value a second time.
        for s in filtered {
            let mut values = Vec::with_capacity(projections.len());
            for p in &projections {
                values.push(eval_expr_bound(&p.expr, &s, None, bindings)?);
            }
            execution.check_rows(out.len().saturating_add(1), "output")?;
            execution.charge_bytes(&mut output_bytes, row_bytes(&values), "output")?;
            out.push(OutRow {
                values,
                scope: s,
                group: None,
            });
        }
    }

    if sel.distinct {
        let mut seen: HashSet<Vec<Value>> = HashSet::new();
        out.retain(|r| seen.insert(r.values.clone()));
    }

    let offset = match &sel.offset {
        Some(e) => eval_const_int_bound(e, bindings)?,
        None => 0,
    };
    let limit = sel
        .limit
        .as_ref()
        .map(|e| eval_const_int_bound(e, bindings))
        .transpose()?;

    if !sel.order_by.is_empty() {
        // Full sorting avoids heap overhead when the entire output fits.
        let retain = limit
            .map(|limit| offset.saturating_add(limit))
            .filter(|&retain| retain < out.len());
        let mut order_key_bytes = 0;
        let keyed = out.into_iter().map(|r| -> Result<_> {
            let mut keys = Vec::with_capacity(sel.order_by.len());
            for ob in &sel.order_by {
                keys.push(order_value(&ob.expr, &r, &names, bindings)?);
            }
            execution.charge_bytes(&mut order_key_bytes, row_bytes(&keys), "order key")?;
            Ok((keys, r))
        });
        let ordered = ordered_limit(
            keyed,
            |a, b| {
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
            },
            retain,
        )?;
        out = ordered.into_iter().map(|(_, r)| r).collect();
    }

    let rows = out
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .map(|r| r.values)
        .collect();

    Ok(QueryResult::Select {
        columns: names,
        rows,
    })
}

fn order_value(
    expr: &Expr,
    row: &OutRow,
    names: &[String],
    bindings: &Bindings<'_>,
) -> Result<Value> {
    if let Expr::Column { table: None, name } = expr {
        if let Some(pos) = names.iter().position(|n| n.eq_ignore_ascii_case(name)) {
            return Ok(row.values[pos].clone());
        }
    }
    eval_expr_bound(expr, &row.scope, row.group.as_deref(), bindings)
}

fn plan_projections<'a>(
    items: &'a [SelectItem],
    layout: &[(String, String)],
) -> Result<Vec<Proj<'a>>> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Star => {
                for (t, c) in layout {
                    out.push(Proj {
                        expr: Cow::Owned(Expr::Column {
                            table: Some(t.clone()),
                            name: c.clone(),
                        }),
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
                            expr: Cow::Owned(Expr::Column {
                                table: Some(lt.clone()),
                                name: c.clone(),
                            }),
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
                    expr: Cow::Borrowed(expr),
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
        Expr::Parameter(p) => p.spelling.clone(),
        Expr::Literal(v) => v.to_display(),
        Expr::Function { name, args, .. } => {
            let inner: Vec<String> = args.iter().map(expr_name).collect();
            format!("{name}({})", inner.join(", "))
        }
        Expr::Star => "*".to_string(),
        _ => "expr".to_string(),
    }
}

/// Table and column names for one source, shared by every row scope.
pub(crate) fn column_names(label: &str, columns: &[ColumnDef]) -> Vec<(Rc<str>, Rc<str>)> {
    let label: Rc<str> = Rc::from(label);
    columns
        .iter()
        .map(|c| (label.clone(), Rc::from(c.name.as_str())))
        .collect()
}

fn row_bytes(row: &Row) -> usize {
    row.iter()
        .fold(0usize, |sum, v| sum.saturating_add(v.payload_bytes()))
}

/// Detect an equi-join: `ON` is a conjunction of `left.col = right.col`
/// comparisons. Returns aligned column indices into the left scope entries
/// and the right row. Anything else (non-equality, mixed predicates, unknown
/// columns) returns `None` so the caller falls back to the nested loop.
#[allow(clippy::too_many_arguments)]
fn equi_join_keys(
    on: Option<&Expr>,
    left_label: &str,
    right_label: &str,
    base_names: &[(Rc<str>, Rc<str>)],
    right_columns: &[ColumnDef],
) -> Option<(Vec<usize>, Vec<usize>)> {
    let on = on?;
    let mut left_keys = Vec::new();
    let mut right_keys = Vec::new();
    let mut ok = true;
    // Collect key pairs from an AND-chain of equality predicates.
    fn collect(
        expr: &Expr,
        left_label: &str,
        right_label: &str,
        base_names: &[(Rc<str>, Rc<str>)],
        right_columns: &[ColumnDef],
        left_keys: &mut Vec<usize>,
        right_keys: &mut Vec<usize>,
        ok: &mut bool,
    ) {
        if !*ok {
            return;
        }
        match expr {
            Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
            } => {
                collect(
                    left,
                    left_label,
                    right_label,
                    base_names,
                    right_columns,
                    left_keys,
                    right_keys,
                    ok,
                );
                collect(
                    right,
                    left_label,
                    right_label,
                    base_names,
                    right_columns,
                    left_keys,
                    right_keys,
                    ok,
                );
            }
            Expr::Binary {
                left,
                op: BinaryOp::Eq,
                right,
            } => {
                // Try left=right, then right=left.
                let (li, ri) = match (
                    resolve_left_join_col(left, left_label, base_names),
                    resolve_right_join_col(right, right_label, right_columns),
                ) {
                    (Some(l), Some(r)) => (l, r),
                    _ => match (
                        resolve_left_join_col(right, left_label, base_names),
                        resolve_right_join_col(left, right_label, right_columns),
                    ) {
                        (Some(l), Some(r)) => (l, r),
                        _ => {
                            *ok = false;
                            return;
                        }
                    },
                };
                left_keys.push(li);
                right_keys.push(ri);
            }
            _ => {
                *ok = false;
            }
        }
    }
    collect(
        on,
        left_label,
        right_label,
        base_names,
        right_columns,
        &mut left_keys,
        &mut right_keys,
        &mut ok,
    );
    if !ok || left_keys.is_empty() {
        return None;
    }
    // Reject duplicate key columns (would make the tuple ambiguous).
    let mut seen = HashSet::new();
    for &k in &left_keys {
        if !seen.insert(k) {
            return None;
        }
    }
    Some((left_keys, right_keys))
}

fn resolve_left_join_col(
    expr: &Expr,
    label: &str,
    columns: &[(Rc<str>, Rc<str>)],
) -> Option<usize> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    if let Some(t) = table {
        if !t.eq_ignore_ascii_case(label) {
            return None;
        }
    }
    let mut idx = None;
    let mut count = 0usize;
    for (i, (_, c)) in columns.iter().enumerate() {
        if c.eq_ignore_ascii_case(name) {
            idx = Some(i);
            count += 1;
        }
    }
    if count == 1 {
        idx
    } else {
        None
    }
}

fn resolve_right_join_col(expr: &Expr, label: &str, columns: &[ColumnDef]) -> Option<usize> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    if let Some(t) = table {
        if !t.eq_ignore_ascii_case(label) {
            return None;
        }
    }
    let mut idx = None;
    let mut count = 0usize;
    for (i, c) in columns.iter().enumerate() {
        if c.name.eq_ignore_ascii_case(name) {
            idx = Some(i);
            count += 1;
        }
    }
    if count == 1 {
        idx
    } else {
        None
    }
}

pub(crate) fn scope_from_row(names: &[(Rc<str>, Rc<str>)], row: &Row) -> Scope {
    Scope {
        entries: names
            .iter()
            .zip(row)
            .map(|((t, c), v)| (t.clone(), c.clone(), v.clone()))
            .collect(),
    }
}

fn null_scope(layout: &[(String, String)]) -> Scope {
    Scope {
        entries: layout
            .iter()
            .map(|(t, c)| (Rc::from(t.as_str()), Rc::from(c.as_str()), Value::Null))
            .collect(),
    }
}

/// Prefer an index on a single-table query; otherwise full scan.
fn build_initial_source(
    cat: &Catalog,
    from: &Option<TableRef>,
    where_clause: &Option<Expr>,
    bindings: &Bindings<'_>,
    budget: &mut QueryBudget,
) -> Result<Source> {
    if let Some(tr) = from {
        if tr.joins.is_empty() {
            let table = crate::query::table(cat, bindings, &tr.name)?;
            let label = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
            if let Some(positions) = lookup_index(table, &label, where_clause, bindings) {
                return build_source(cat, from, Some(&positions), bindings, budget);
            }
        }
    }
    build_source(cat, from, None, bindings, budget)
}

/// Candidate lookup only: callers always evaluate the complete predicate.
/// Conjunctions can use composite equality indexes or any usable sub-index;
/// disjunctions use an index only when both branches provide candidates.
pub(crate) fn lookup_index(
    table: &Table,
    label: &str,
    where_clause: &Option<Expr>,
    bindings: &Bindings<'_>,
) -> Option<Vec<usize>> {
    lookup_candidates(table, label, where_clause.as_ref()?, bindings)
}

fn equality_terms(
    expr: &Expr,
    label: &str,
    terms: &mut Vec<(String, Value)>,
    bindings: &Bindings<'_>,
) {
    if let Expr::Binary { left, op, right } = expr {
        if *op == BinaryOp::And {
            equality_terms(left, label, terms, bindings);
            equality_terms(right, label, terms, bindings);
        } else if *op == BinaryOp::Eq {
            for (column, value) in [
                (left.as_ref(), right.as_ref()),
                (right.as_ref(), left.as_ref()),
            ] {
                if let Expr::Column { table, name } = column {
                    if table.as_ref().is_none_or(|t| t.eq_ignore_ascii_case(label)) {
                        if let Some(v) = constant_value(value, bindings) {
                            terms.push((name.clone(), v));
                        }
                    }
                }
            }
        }
    }
}

/// Constant operand of a comparison: a literal or a bound parameter.
fn constant_value(expr: &Expr, bindings: &Bindings<'_>) -> Option<Value> {
    match expr {
        Expr::Literal(v) => Some(v.clone()),
        Expr::Parameter(p) => bindings.get(p.slot).ok().cloned(),
        _ => None,
    }
}

/// Mirror a comparison so the indexed column is always the left operand.
/// Other operators pass through and are rejected by `range_term`.
fn flipped(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        other => other,
    }
}

/// `column <op> constant` (in either operand order) for the range operators.
fn range_term(
    expr: &Expr,
    label: &str,
    bindings: &Bindings<'_>,
) -> Option<(String, BinaryOp, Value)> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    let column_of = |e: &Expr| match e {
        Expr::Column { table, name }
            if table.as_ref().is_none_or(|t| t.eq_ignore_ascii_case(label)) =>
        {
            Some(name.clone())
        }
        _ => None,
    };
    let (column, op, bound) = match (column_of(left), column_of(right)) {
        (Some(column), None) => (column, *op, right.as_ref()),
        (None, Some(column)) => (column, flipped(*op), left.as_ref()),
        _ => return None,
    };
    if !matches!(
        op,
        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
    ) {
        return None;
    }
    Some((column, op, constant_value(bound, bindings)?))
}

/// Key range of one comparison in the index's `Value` order, which is also the
/// order SQL comparisons use, so the range holds a superset of matching keys.
fn range_bounds(value: &Value, op: BinaryOp) -> (Bound<Vec<Value>>, Bound<Vec<Value>>) {
    let key = vec![value.clone()];
    match op {
        BinaryOp::Lt => (Bound::Unbounded, Bound::Excluded(key)),
        BinaryOp::LtEq => (Bound::Unbounded, Bound::Included(key)),
        BinaryOp::Gt => (Bound::Excluded(key), Bound::Unbounded),
        _ => (Bound::Included(key), Bound::Unbounded),
    }
}

fn lookup_candidates(
    table: &Table,
    label: &str,
    expr: &Expr,
    bindings: &Bindings<'_>,
) -> Option<Vec<usize>> {
    let mut terms = Vec::new();
    equality_terms(expr, label, &mut terms, bindings);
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
                    .map(|(_, v)| v.clone())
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
    // A single-column index can also restrict a range predicate to its keys.
    if let Some((column, op, value)) = range_term(expr, label, bindings) {
        // Every comparison with NULL is unknown, so no row can match.
        if value.is_null() {
            return Some(Vec::new());
        }
        for idx in table.indexes.values() {
            if idx.columns.len() != 1 || !idx.columns[0].eq_ignore_ascii_case(&column) {
                continue;
            }
            let mut positions: Vec<usize> = idx
                .map
                .range(range_bounds(&value, op))
                .flat_map(|(_, positions)| positions.iter().copied())
                .collect();
            positions.sort_unstable();
            positions.dedup();
            // Every index on this column holds the same keys, so one is enough.
            return Some(positions);
        }
    }
    if let Expr::Binary { left, op, right } = expr {
        match op {
            BinaryOp::And => match (
                lookup_candidates(table, label, left, bindings),
                lookup_candidates(table, label, right, bindings),
            ) {
                (Some(a), Some(b)) => Some(if a.len() <= b.len() { a } else { b }),
                (Some(a), None) | (None, Some(a)) => Some(a),
                _ => None,
            },
            BinaryOp::Or => {
                let mut positions = lookup_candidates(table, label, left, bindings)?;
                positions.extend(lookup_candidates(table, label, right, bindings)?);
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
    bindings: &Bindings<'_>,
    budget: &mut QueryBudget,
) -> Result<Source> {
    let tr = match from {
        Some(tr) => tr,
        None => {
            budget.check_rows(1)?;
            return Ok((vec![Scope::default()], Vec::new()));
        }
    };
    let base = crate::query::table(cat, bindings, &tr.name)?;
    let candidate_count = positions.map_or(base.rows.len(), |positions| {
        positions.iter().filter(|&&i| i < base.rows.len()).count()
    });
    budget.check_rows(candidate_count)?;
    let base_label = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
    let mut layout: Vec<(String, String)> = base
        .columns
        .iter()
        .map(|c| (base_label.clone(), c.name.clone()))
        .collect();
    let base_names = column_names(&base_label, &base.columns);
    let mut scopes: Vec<Scope> = Vec::with_capacity(candidate_count);
    let mut scope_bytes: Vec<usize> = Vec::with_capacity(candidate_count);
    let mut used = 0usize;
    {
        // Charge each candidate row before its scope is built, in one pass.
        let mut push = |i: usize| -> Result<()> {
            bindings.step(1)?;
            let row = &base.rows[i];
            let bytes = row_bytes(row);
            budget.charge_bytes(&mut used, bytes)?;
            scope_bytes.push(bytes);
            scopes.push(scope_from_row(&base_names, row));
            Ok(())
        };
        match positions {
            Some(p) => {
                for &i in p {
                    if i < base.rows.len() {
                        push(i)?;
                    }
                }
            }
            None => {
                for i in 0..base.rows.len() {
                    push(i)?;
                }
            }
        }
    }

    for join in &tr.joins {
        let right = crate::query::table(cat, bindings, &join.table)?;
        let rlabel = join.alias.clone().unwrap_or_else(|| join.table.clone());
        for c in &right.columns {
            layout.push((rlabel.clone(), c.name.clone()));
        }
        if scopes.is_empty() {
            continue;
        }
        let rlabel: Rc<str> = Rc::from(rlabel.as_str());
        let right_names: Vec<Rc<str>> = right
            .columns
            .iter()
            .map(|c| Rc::from(c.name.as_str()))
            .collect();
        let right_bytes: Vec<usize> = right.rows.iter().map(row_bytes).collect();
        let left_label = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
        let equi = equi_join_keys(
            join.on.as_ref(),
            &left_label,
            &rlabel,
            &base_names,
            &right.columns,
        );
        let mut next = Vec::new();
        let mut next_bytes = Vec::new();
        let mut used = 0usize;
        if let Some((left_keys, right_keys)) = equi {
            // Hash join: build a map from the right join key to row positions,
            // then probe with each left scope. Pair budget keeps nested-loop
            // semantics (left_count * right_count attempted pairs).
            budget.take_join_pairs(scopes.len().saturating_mul(right.rows.len()))?;
            let mut right_map: HashMap<Vec<Value>, Vec<usize>> = HashMap::new();
            let execution = bindings.execution_limits();
            let mut hash_bytes = 0;
            execution.check_rows(right.rows.len(), "hash build")?;
            for (ri, rrow) in right.rows.iter().enumerate() {
                bindings.step(1)?;
                let mut key = Vec::with_capacity(right_keys.len());
                let mut has_null = false;
                for &ki in &right_keys {
                    let v = &rrow[ki];
                    if v.is_null() {
                        has_null = true;
                        break;
                    }
                    execution.charge_bytes(&mut hash_bytes, v.payload_bytes(), "hash build")?;
                    key.push(v.clone());
                }
                if has_null {
                    continue;
                }
                right_map.entry(key).or_default().push(ri);
            }
            for (left, &left_bytes) in scopes.iter().zip(&scope_bytes) {
                bindings.step(1)?;
                let mut lkey = Vec::with_capacity(left_keys.len());
                let mut has_null = false;
                for &li in &left_keys {
                    let v = left.entries[li].2.clone();
                    if v.is_null() {
                        has_null = true;
                        break;
                    }
                    lkey.push(v);
                }
                let mut matched = false;
                if !has_null {
                    if let Some(bucket) = right_map.get(&lkey) {
                        for &ri in bucket {
                            bindings.step(1)?;
                            let rrow = &right.rows[ri];
                            let rbytes = right_bytes[ri];
                            budget.check_row_push(next.len())?;
                            let mut combined = left.clone();
                            for (name, v) in right_names.iter().zip(rrow.iter()) {
                                combined
                                    .entries
                                    .push((rlabel.clone(), name.clone(), v.clone()));
                            }
                            let bytes = left_bytes.saturating_add(rbytes);
                            budget.charge_bytes(&mut used, bytes)?;
                            next_bytes.push(bytes);
                            next.push(combined);
                            matched = true;
                        }
                    }
                }
                if !matched && join.kind == JoinKind::Left {
                    budget.check_row_push(next.len())?;
                    budget.charge_bytes(&mut used, left_bytes)?;
                    let mut combined = left.clone();
                    for name in &right_names {
                        combined
                            .entries
                            .push((rlabel.clone(), name.clone(), Value::Null));
                    }
                    next_bytes.push(left_bytes);
                    next.push(combined);
                }
            }
        } else {
            // Nested-loop fallback (non-equi or unknown ON).
            for (left, &left_bytes) in scopes.iter().zip(&scope_bytes) {
                let mut matched = false;
                for (rrow, &rbytes) in right.rows.iter().zip(&right_bytes) {
                    bindings.step(1)?;
                    budget.take_join_pair()?;
                    let mut combined = left.clone();
                    for (name, v) in right_names.iter().zip(rrow.iter()) {
                        combined
                            .entries
                            .push((rlabel.clone(), name.clone(), v.clone()));
                    }
                    let keep = match &join.on {
                        Some(e) => sql_truthy(&eval_expr_bound(e, &combined, None, bindings)?)?,
                        None => true,
                    };
                    if keep {
                        budget.check_row_push(next.len())?;
                        let bytes = left_bytes.saturating_add(rbytes);
                        budget.charge_bytes(&mut used, bytes)?;
                        next_bytes.push(bytes);
                        next.push(combined);
                        matched = true;
                    }
                }
                if !matched && join.kind == JoinKind::Left {
                    budget.check_row_push(next.len())?;
                    budget.charge_bytes(&mut used, left_bytes)?;
                    let mut combined = left.clone();
                    for name in &right_names {
                        combined
                            .entries
                            .push((rlabel.clone(), name.clone(), Value::Null));
                    }
                    next_bytes.push(left_bytes);
                    next.push(combined);
                }
            }
        }
        scopes = next;
        scope_bytes = next_bytes;
    }

    Ok((scopes, layout))
}
