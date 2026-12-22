//! Catalog-wide relational constraints and bounded referential actions.
use crate::ast::{
    AlterTableAction, BinaryOp, ColumnDef, Expr, ForeignKeyAction, Statement, TableConstraint,
    UnaryOp,
};
use crate::catalog::{resolve_columns, Catalog, Table};
use crate::eval::{eval_expr_bound, sql_truthy};
use crate::exec::QueryResult;
use crate::params::Bindings;
use crate::{Error, Result, Row, Value};
use std::collections::{BTreeMap, HashSet};

fn inner(mut constraint: &TableConstraint) -> &TableConstraint {
    while let TableConstraint::Named {
        constraint: nested, ..
    } = constraint
    {
        constraint = nested;
    }
    constraint
}
fn positions(table: &Table, columns: &[String]) -> Result<Vec<usize>> {
    if columns.is_empty() {
        return Err(Error::new("constraint needs at least one column"));
    }
    let positions = resolve_columns(&table.columns, columns)?;
    if positions.iter().collect::<HashSet<_>>().len() != positions.len() {
        return Err(Error::new("duplicate constraint column"));
    }
    Ok(positions)
}
fn key(row: &Row, positions: &[usize]) -> Vec<Value> {
    positions.iter().map(|&i| row[i].clone()).collect()
}
fn normalized_key(table: &Table, row: &Row, positions: &[usize]) -> Vec<Value> {
    positions
        .iter()
        .map(|&i| {
            table.columns[i]
                .collation
                .unwrap_or_default()
                .normalize(row[i].clone())
        })
        .collect()
}
fn has_null(values: &[Value]) -> bool {
    values.iter().any(Value::is_null)
}
fn keys(cat: &Catalog, table: &Table) -> Vec<Vec<String>> {
    table
        .columns
        .iter()
        .filter(|c| c.primary_key || c.unique)
        .map(|c| vec![c.name.clone()])
        .chain(
            table
                .indexes
                .values()
                .filter(|i| i.unique)
                .map(|i| i.columns.clone()),
        )
        .chain(
            cat.constraints_for_table(table)
                .into_iter()
                .flatten()
                .filter_map(|c| match inner(c) {
                    TableConstraint::PrimaryKey { columns }
                    | TableConstraint::Unique { columns } => Some(columns.clone()),
                    _ => None,
                }),
        )
        .collect()
}
fn parent_columns(cat: &Catalog, parent: &Table, requested: &[String]) -> Result<Vec<String>> {
    let columns = if requested.is_empty() {
        let column_pk = parent
            .columns
            .iter()
            .filter(|c| c.primary_key)
            .map(|c| c.name.clone())
            .collect::<Vec<_>>();
        if !column_pk.is_empty() {
            column_pk
        } else {
            cat.constraints_for_table(parent)
                .into_iter()
                .flatten()
                .find_map(|c| match inner(c) {
                    TableConstraint::PrimaryKey { columns } => Some(columns.clone()),
                    _ => None,
                })
                .ok_or_else(|| Error::new("referenced table has no PRIMARY KEY"))?
        }
    } else {
        requested.to_vec()
    };
    let wanted = positions(parent, &columns)?;
    if !keys(cat, parent)
        .iter()
        .any(|candidate| positions(parent, candidate).is_ok_and(|p| p == wanted))
    {
        return Err(Error::new(
            "foreign key target must match a PRIMARY KEY or UNIQUE key",
        ));
    }
    Ok(columns)
}
fn check_expr(expr: &Expr, table: &Table) -> Result<()> {
    crate::params::preflight_expr(expr, &Bindings::empty())?;
    expression_sql(expr)?;
    let mut todo = vec![expr];
    while let Some(expr) = todo.pop() {
        match expr {
            Expr::Parameter(_) => {
                return Err(Error::new(
                    "parameters are not allowed in CHECK constraints",
                ))
            }
            Expr::Column {
                table: Some(label), ..
            } if !label.eq_ignore_ascii_case(&table.name) => {
                return Err(Error::new("CHECK may refer only to its own table"))
            }
            _ => {}
        }
        todo.extend(crate::validate::children(expr));
    }
    crate::validate::expression(
        expr,
        &crate::validate::table_scope(table, &table.name),
        false,
        &Bindings::empty(),
    )
}

/// Validate local keys/CHECKs before any statement can publish its rows.
pub(crate) fn validate_local_bound(cat: &Catalog, bindings: &Bindings<'_>) -> Result<()> {
    for (name, _, table, constraints) in cat.constraint_entries()? {
        bindings.step(1)?;
        let mut names = HashSet::new();
        let mut primary = usize::from(table.columns.iter().any(|c| c.primary_key));
        for constraint in constraints {
            if let TableConstraint::Named { name, constraint } = constraint {
                if name.is_empty()
                    || !names.insert(name.to_ascii_lowercase())
                    || matches!(**constraint, TableConstraint::Named { .. })
                {
                    return Err(Error::new("empty, duplicate or nested constraint name"));
                }
            }
            match inner(constraint) {
                TableConstraint::PrimaryKey { columns } | TableConstraint::Unique { columns } => {
                    let pk = matches!(inner(constraint), TableConstraint::PrimaryKey { .. });
                    primary += usize::from(pk);
                    let positions = positions(table, columns)?;
                    let mut seen = HashSet::new();
                    for row in &table.rows {
                        bindings.step(1)?;
                        let key = normalized_key(table, row, &positions);
                        if pk && has_null(&key) {
                            return Err(Error::new("PRIMARY KEY columns cannot be NULL"));
                        }
                        if !has_null(&key) && !seen.insert(key) {
                            return Err(Error::new(
                                "duplicate value violates table key constraint",
                            ));
                        }
                    }
                }
                TableConstraint::Check { expr } => {
                    check_expr(expr, table)?;
                    let mut scope = crate::validate::table_scope(table, &table.name);
                    for row in &table.rows {
                        bindings.step(1)?;
                        for (entry, value) in scope.entries.iter_mut().zip(row) {
                            entry.2 = value.clone();
                        }
                        let value = eval_expr_bound(expr, &scope, None, bindings)?;
                        if !value.is_null() && !sql_truthy(&value)? {
                            return Err(Error::new(format!(
                                "CHECK constraint failed on table '{}'",
                                table.name
                            )));
                        }
                    }
                }
                TableConstraint::ForeignKey {
                    columns,
                    referenced_table,
                    referenced_columns,
                    ..
                } => {
                    positions(table, columns)?;
                    if referenced_table.is_empty() {
                        return Err(Error::new("foreign key needs a referenced table"));
                    }
                    if !referenced_columns.is_empty() && columns.len() != referenced_columns.len() {
                        return Err(Error::new("foreign key column count mismatch"));
                    }
                    if let Ok(parent) = cat.get_table(referenced_table) {
                        let parent_columns = parent_columns(cat, parent, referenced_columns)?;
                        if columns.len() != parent_columns.len() {
                            return Err(Error::new("foreign key column count mismatch"));
                        }
                    }
                }
                TableConstraint::Named { .. } => unreachable!(),
            }
            // SQL text is the persistent representation. Verify that its size
            // and parser nesting fit the loader before staged metadata can be
            // published, including constraints supplied through the AST API.
            decode_clause(&clause(constraint))?;
        }
        if primary > 1 {
            return Err(Error::new(format!(
                "only one PRIMARY KEY is allowed on table '{name}'"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_local(cat: &Catalog) -> Result<()> {
    validate_local_bound(cat, &Bindings::empty())
}
pub(crate) fn validate_catalog_bound(cat: &Catalog, bindings: &Bindings<'_>) -> Result<()> {
    validate_local_bound(cat, bindings)?;
    if !bindings.foreign_keys() {
        return Ok(());
    }
    for (name, _, table, constraints) in cat.constraint_entries()? {
        for constraint in constraints {
            if let TableConstraint::ForeignKey {
                columns,
                referenced_table,
                referenced_columns,
                ..
            } = inner(constraint)
            {
                let child = positions(table, columns)?;
                let mut needed = Vec::new();
                for row in &table.rows {
                    bindings.step(1)?;
                    let key = key(row, &child);
                    if !has_null(&key) {
                        needed.push(key);
                    }
                }
                let parent = match cat.get_table(referenced_table) {
                    Ok(parent) => parent,
                    Err(_) if needed.is_empty() => continue,
                    Err(_) => {
                        return Err(Error::new(format!(
                            "foreign key references missing table '{referenced_table}'"
                        )))
                    }
                };
                let parent_positions =
                    positions(parent, &parent_columns(cat, parent, referenced_columns)?)?;
                let mut available = HashSet::new();
                for row in &parent.rows {
                    bindings.step(1)?;
                    available.insert(key(row, &parent_positions));
                }
                if needed.iter().any(|k| !available.contains(k)) {
                    return Err(Error::new(format!(
                        "foreign key constraint failed on table '{name}'"
                    )));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn create_table(
    cat: &mut Catalog,
    name: &str,
    if_not_exists: bool,
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
    temporary: bool,
) -> Result<QueryResult> {
    let key = Catalog::bare_table_name(name);
    let exists = if temporary {
        cat.temp.tables.contains_key(&key)
    } else {
        cat.tables.contains_key(&key)
    };
    if exists && if_not_exists {
        return Ok(QueryResult::command("CREATE TABLE"));
    }
    let mut staged = cat.clone();
    crate::exec::create_table_into(
        &mut staged,
        name.into(),
        if_not_exists,
        columns.to_vec(),
        temporary,
    )?;
    staged.set_table_constraints(&key, temporary, constraints.to_vec());
    *cat = staged;
    Ok(QueryResult::command("CREATE TABLE"))
}

pub(crate) fn guard_drop_table(cat: &Catalog, name: &str) -> Result<()> {
    for (child, constraints) in cat.constraints.iter().chain(cat.temp.constraints.iter()) {
        if child.eq_ignore_ascii_case(name) {
            continue;
        }
        if constraints.iter().any(|c|matches!(inner(c),TableConstraint::ForeignKey{referenced_table,..} if referenced_table.eq_ignore_ascii_case(name))) {return Err(Error::new("cannot drop a table referenced by a foreign key"));}
    }
    Ok(())
}

#[derive(Clone)]
struct Change {
    table: String,
    old: Row,
    new: Option<Row>,
}

/// Follow immediate actions in breadth-first rounds with a fixed work bound.
/// The caller stages the catalog, so a failed action cannot publish partial rows.
pub(crate) fn apply_references_bound(
    before: &Catalog,
    after: &mut Catalog,
    bindings: &Bindings<'_>,
) -> Result<()> {
    if !bindings.foreign_keys() {
        return Ok(());
    }
    let mut changes = Vec::new();
    // UPDATE keeps row positions and DELETE keeps survivor order. Retain those
    // identities while cascade deletes compact the staged tables; key swaps
    // must follow the original child, not whichever row now owns its key.
    let mut origins = BTreeMap::<String, Vec<usize>>::new();
    let mut direct_updates = BTreeMap::<(String, usize), Row>::new();
    for (name, old) in &before.tables {
        let Some(new) = after.tables.get(name) else {
            continue;
        };
        if old.columns != new.columns {
            continue;
        }
        if old.rows.len() == new.rows.len() {
            origins.insert(name.clone(), (0..old.rows.len()).collect());
            for (index, (old, new)) in old.rows.iter().zip(&new.rows).enumerate() {
                bindings.step(1)?;
                if old != new {
                    direct_updates.insert((name.clone(), index), new.clone());
                    changes.push(Change {
                        table: name.clone(),
                        old: old.clone(),
                        new: Some(new.clone()),
                    });
                }
            }
        } else if old.rows.len() > new.rows.len() {
            let mut survivors = Vec::with_capacity(new.rows.len());
            let mut remaining = new.rows.iter().peekable();
            for (index, row) in old.rows.iter().enumerate() {
                bindings.step(1)?;
                if remaining.peek() == Some(&row) {
                    remaining.next();
                    survivors.push(index);
                } else {
                    changes.push(Change {
                        table: name.clone(),
                        old: row.clone(),
                        new: None,
                    });
                }
            }
            origins.insert(name.clone(), survivors);
        }
    }
    let mut work = 0usize;
    // Remember each constraint's latest demand by stable child identity.
    // Composite targets can refine over several rounds, so only surviving
    // cells at the fixed point must agree. Deletion dominates column actions.
    let mut demands = BTreeMap::<(String, usize, usize), BTreeMap<usize, Value>>::new();
    let mut deleted = HashSet::new();
    let mut modified_tables = HashSet::new();
    for _ in 0..64 {
        if changes.is_empty() {
            break;
        }
        let snapshot = after.clone();
        let mut updates = BTreeMap::<(String, usize), Option<Row>>::new();
        for change in &changes {
            bindings.step(1)?;
            work = work.saturating_add(1);
            if work > 100_000 {
                return Err(Error::new("foreign key cascade work limit exceeded"));
            }
            let parent = snapshot.get_table(&change.table)?;
            for (child_name, constraints) in &snapshot.constraints {
                let child = snapshot.get_table(child_name)?;
                for (constraint_index, constraint) in constraints.iter().enumerate() {
                    let TableConstraint::ForeignKey {
                        columns,
                        referenced_table,
                        referenced_columns,
                        on_delete,
                        on_update,
                    } = inner(constraint)
                    else {
                        continue;
                    };
                    if !referenced_table.eq_ignore_ascii_case(&change.table) {
                        continue;
                    }
                    let parent_positions = positions(
                        parent,
                        &parent_columns(&snapshot, parent, referenced_columns)?,
                    )?;
                    let old_key = key(&change.old, &parent_positions);
                    if has_null(&old_key) {
                        continue;
                    }
                    let new_key = change.new.as_ref().map(|row| key(row, &parent_positions));
                    if new_key.as_ref() == Some(&old_key) {
                        continue;
                    }
                    let action = if change.new.is_some() {
                        *on_update
                    } else {
                        *on_delete
                    };
                    if action == ForeignKeyAction::NoAction {
                        continue;
                    }
                    let child_positions = positions(child, columns)?;
                    for (index, row) in child.rows.iter().enumerate() {
                        bindings.step(1)?;
                        work = work.saturating_add(1);
                        if work > 100_000 {
                            return Err(Error::new("foreign key cascade work limit exceeded"));
                        }
                        let origin = origins[child_name][index];
                        let original = &before.get_table(child_name)?.rows[origin];
                        let child_key = key(original, &child_positions);
                        if has_null(&child_key) || child_key != old_key {
                            continue;
                        }
                        // An explicit child-key reassignment has already
                        // selected its new parent. Validate that reference at
                        // the end, without interpreting its new value as an
                        // old parent key (especially during a permutation).
                        if direct_updates
                            .get(&(child_name.clone(), origin))
                            .is_some_and(|direct| key(direct, &child_positions) != child_key)
                        {
                            continue;
                        }
                        if action == ForeignKeyAction::Restrict {
                            return Err(Error::new(
                                "foreign key RESTRICT action prevented parent change",
                            ));
                        }
                        let entry = updates
                            .entry((child_name.clone(), index))
                            .or_insert_with(|| Some(row.clone()));
                        if action == ForeignKeyAction::Cascade && new_key.is_none() {
                            *entry = None;
                            continue;
                        }
                        if let Some(updated) = entry {
                            for (position, &column) in child_positions.iter().enumerate() {
                                let value = match action {
                                    ForeignKeyAction::Cascade => {
                                        new_key.as_ref().expect("update key")[position].clone()
                                    }
                                    ForeignKeyAction::SetNull => Value::Null,
                                    ForeignKeyAction::SetDefault => {
                                        child.columns[column].default.clone().unwrap_or(Value::Null)
                                    }
                                    _ => unreachable!(),
                                }
                                .coerce_to(child.columns[column].data_type)?;
                                let cell = demands
                                    .entry((child_name.clone(), origin, column))
                                    .or_default();
                                cell.insert(constraint_index, value.clone());
                                bindings.step(1)?;
                                work = work.saturating_add(1);
                                if work > 100_000 {
                                    return Err(Error::new(
                                        "foreign key cascade work limit exceeded",
                                    ));
                                }
                                updated[column] = value;
                            }
                        }
                    }
                }
            }
        }
        changes.clear();
        let mut touched = HashSet::new();
        for ((name, index), new) in &updates {
            let old = snapshot.get_table(name)?.rows[*index].clone();
            if new.as_ref() != Some(&old) {
                changes.push(Change {
                    table: name.clone(),
                    old: before.get_table(name)?.rows[origins[name][*index]].clone(),
                    new: new.clone(),
                });
            }
            touched.insert(name.clone());
        }
        for name in touched {
            let table = after.get_table_mut(&name)?;
            let previous_origins = std::mem::take(origins.get_mut(&name).expect("row origins"));
            let mut next_origins = Vec::with_capacity(table.rows.len());
            let mut removed = HashSet::new();
            let mut row_updates = Vec::new();
            for (i, origin) in previous_origins.into_iter().enumerate() {
                match updates.get(&(name.clone(), i)) {
                    Some(None) => {
                        removed.insert(i);
                        deleted.insert((name.clone(), origin));
                    }
                    update => {
                        if let Some(Some(row)) = update {
                            row_updates.push((next_origins.len(), row.clone()));
                        }
                        next_origins.push(origin);
                    }
                }
            }
            // The normal removal API records pre-compaction offsets for v2's
            // stable row identities. Intermediate cascade rows may violate a
            // local constraint until a later round refines or deletes them.
            // Only row/schema data is consulted during propagation; rebuild
            // the private staged index maps once the final rows are known.
            if !removed.is_empty() {
                table.remove_rows(&removed)?;
            }
            for (index, row) in row_updates {
                table.rows[index] = row;
            }
            origins.insert(name.clone(), next_origins);
            modified_tables.insert(name);
        }
    }
    if !changes.is_empty() {
        return Err(Error::new("foreign key cascade depth limit exceeded"));
    }
    for ((name, origin, _), cell) in demands {
        bindings.step(1)?;
        work = work.saturating_add(1);
        if !deleted.contains(&(name, origin)) {
            bindings.step(cell.len() as u64)?;
            work = work.saturating_add(cell.len());
            if work > 100_000 {
                return Err(Error::new("foreign key cascade work limit exceeded"));
            }
            let mut values = cell.values();
            let first = values.next();
            if values.any(|value| Some(value) != first) {
                return Err(Error::new("conflicting foreign key cascade actions"));
            }
        }
        if work > 100_000 {
            return Err(Error::new("foreign key cascade work limit exceeded"));
        }
    }
    for name in modified_tables {
        let table = after.get_table_mut(&name)?;
        bindings.step(table.rows.len() as u64)?;
        work = work.saturating_add(table.rows.len());
        if work > 100_000 {
            return Err(Error::new("foreign key cascade work limit exceeded"));
        }
        table.rebuild_indexes()?;
    }
    Ok(())
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
fn column_list(columns: &[String]) -> String {
    columns
        .iter()
        .map(|name| quote(name))
        .collect::<Vec<_>>()
        .join(", ")
}
fn action_sql(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::NoAction => "NO ACTION",
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::SetDefault => "SET DEFAULT",
    }
}
fn clause(constraint: &TableConstraint) -> String {
    match constraint {
        TableConstraint::Named { name, constraint } => {
            format!("CONSTRAINT {} {}", quote(name), clause(constraint))
        }
        TableConstraint::PrimaryKey { columns } => {
            format!("PRIMARY KEY ({})", column_list(columns))
        }
        TableConstraint::Unique { columns } => format!("UNIQUE ({})", column_list(columns)),
        TableConstraint::Check { expr } => format!(
            "CHECK ({})",
            expression_sql(expr).unwrap_or_else(|_| "__invalid_constraint()".into())
        ),
        TableConstraint::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            on_delete,
            on_update,
        } => format!(
            "FOREIGN KEY ({}) REFERENCES {}{} ON DELETE {} ON UPDATE {}",
            column_list(columns),
            quote(referenced_table),
            if referenced_columns.is_empty() {
                String::new()
            } else {
                format!(" ({})", column_list(referenced_columns))
            },
            action_sql(*on_delete),
            action_sql(*on_update)
        ),
    }
}
pub(crate) fn schema_lines(cat: &Catalog, table: &Table) -> Vec<String> {
    cat.constraints
        .get(&table.name.to_ascii_lowercase())
        .into_iter()
        .flatten()
        .map(clause)
        .collect()
}

/// Foreign keys follow every table and index definition during schema replay.
pub(crate) fn schema_create_lines(cat: &Catalog, table: &Table) -> Vec<String> {
    cat.constraints
        .get(&table.name.to_ascii_lowercase())
        .into_iter()
        .flatten()
        .filter(|constraint| !matches!(inner(constraint), TableConstraint::ForeignKey { .. }))
        .map(clause)
        .collect()
}
pub(crate) fn schema_foreign_lines(cat: &Catalog) -> Vec<String> {
    let mut statements = Vec::new();
    for (name, constraints) in &cat.constraints {
        for constraint in constraints {
            if matches!(inner(constraint), TableConstraint::ForeignKey { .. }) {
                statements.push(format!(
                    "ALTER TABLE {} ADD {};\n",
                    quote(name),
                    clause(constraint)
                ));
            }
        }
    }
    statements
}

/// Stored constraints are one parser-checked clause, never executable commands.
pub(crate) fn decode_clause(sql: &str) -> Result<TableConstraint> {
    if sql.len() > 16 * 1024 * 1024 {
        return Err(Error::new("stored constraint exceeds size limit"));
    }
    let statement = format!("CREATE TABLE __constraint_record (__placeholder INT, {sql})");
    let mut statements = crate::parser::parse_statements(&statement)?;
    if statements.len() != 1 {
        return Err(Error::new("invalid stored constraint"));
    }
    match statements.pop() {
        Some(Statement::CreateConstrainedTable {
            name,
            columns,
            mut constraints,
            ..
        }) if name == "__constraint_record"
            && columns.len() == 1
            && columns[0].name == "__placeholder"
            && constraints.len() == 1 =>
        {
            Ok(constraints.remove(0))
        }
        _ => Err(Error::new("invalid stored constraint")),
    }
}

/// Preserve precedence and associativity without turning flat operator chains
/// into deeply nested parentheses that the bounded parser cannot replay.
fn expression_sql(expr: &Expr) -> Result<String> {
    expression_sql_at(expr, 0)
}

fn expression_precedence(expr: &Expr) -> u8 {
    match expr {
        Expr::Binary {
            op: BinaryOp::Or, ..
        } => 1,
        Expr::Binary {
            op: BinaryOp::And, ..
        } => 2,
        Expr::Unary {
            op: UnaryOp::Not, ..
        } => 3,
        Expr::Binary {
            op: BinaryOp::Add | BinaryOp::Sub,
            ..
        } => 6,
        Expr::Binary {
            op: BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod,
            ..
        } => 7,
        Expr::Binary {
            op: BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::Shl | BinaryOp::Shr,
            ..
        } => 5,
        Expr::Binary {
            op: BinaryOp::Concat | BinaryOp::JsonArrow | BinaryOp::JsonArrowText,
            ..
        } => 8,
        Expr::Binary { .. }
        | Expr::IsNull { .. }
        | Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::Like { .. }
        | Expr::Glob { .. }
        | Expr::Is { .. } => 4,
        Expr::Unary {
            op: UnaryOp::Neg | UnaryOp::BitNot,
            ..
        } => 9,
        Expr::Literal(Value::Integer(value)) if *value < 0 => 9,
        Expr::Literal(Value::Real(value)) if value.is_sign_negative() && value.is_finite() => 9,
        _ => 10,
    }
}

fn expression_sql_at(expr: &Expr, minimum_precedence: u8) -> Result<String> {
    let precedence = expression_precedence(expr);
    let sql = match expr {
        Expr::Literal(value) => match value {
            Value::Null => "NULL".into(),
            Value::Boolean(value) => if *value { "TRUE" } else { "FALSE" }.into(),
            Value::Integer(value) => value.to_string(),
            Value::Real(value) if value.is_finite() => {
                let text = value.to_string();
                if text.contains(['.', 'e', 'E']) {
                    text
                } else {
                    format!("{text}.0")
                }
            }
            Value::Real(value) => format!("CAST('{}' AS REAL)", value),
            Value::Text(value) => format!("'{}'", value.replace('\'', "''")),
            Value::Blob(_) => value.to_display(),
        },
        Expr::Column { table, name } => format!(
            "{}{}",
            table
                .as_ref()
                .map(|name| format!("{}.", quote(name)))
                .unwrap_or_default(),
            quote(name)
        ),
        Expr::Unary { op, expr } => format!(
            "{} {}",
            match op {
                UnaryOp::Neg => "-",
                UnaryOp::Not => "NOT",
                UnaryOp::BitNot => "~",
            },
            expression_sql_at(expr, precedence)?
        ),
        Expr::Binary { left, op, right } => format!(
            "{} {} {}",
            expression_sql_at(left, precedence)?,
            match op {
                BinaryOp::Add => "+",
                BinaryOp::Sub => "-",
                BinaryOp::Mul => "*",
                BinaryOp::Div => "/",
                BinaryOp::Mod => "%",
                BinaryOp::Concat => "||",
                BinaryOp::JsonArrow => "->",
                BinaryOp::JsonArrowText => "->>",
                BinaryOp::Eq => "=",
                BinaryOp::Neq => "!=",
                BinaryOp::Lt => "<",
                BinaryOp::LtEq => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::GtEq => ">=",
                BinaryOp::And => "AND",
                BinaryOp::Or => "OR",
                BinaryOp::BitAnd => "&",
                BinaryOp::BitOr => "|",
                BinaryOp::Shl => "<<",
                BinaryOp::Shr => ">>",
            },
            expression_sql_at(right, precedence + 1)?
        ),
        Expr::Function {
            name,
            args,
            distinct,
            filter,
        } => {
            let mut out = format!(
                "{}({}{})",
                name,
                if *distinct { "DISTINCT " } else { "" },
                args.iter()
                    .map(expression_sql)
                    .collect::<Result<Vec<_>>>()?
                    .join(", ")
            );
            if let Some(filter) = filter {
                out.push_str(&format!(" FILTER (WHERE {})", expression_sql(filter)?));
            }
            out
        }
        Expr::IsNull { expr, negated } => format!(
            "{} IS {}NULL",
            expression_sql_at(expr, precedence)?,
            if *negated { "NOT " } else { "" }
        ),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => format!(
            "{} {}BETWEEN {} AND {}",
            expression_sql_at(expr, precedence)?,
            if *negated { "NOT " } else { "" },
            expression_sql_at(low, precedence + 1)?,
            expression_sql_at(high, precedence + 1)?
        ),
        Expr::InList {
            expr,
            list,
            negated,
        } => format!(
            "{} {}IN ({})",
            expression_sql_at(expr, precedence)?,
            if *negated { "NOT " } else { "" },
            list.iter()
                .map(expression_sql)
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        ),
        Expr::Like {
            expr,
            pattern,
            negated,
        } => format!(
            "{} {}LIKE {}",
            expression_sql_at(expr, precedence)?,
            if *negated { "NOT " } else { "" },
            expression_sql_at(pattern, precedence + 1)?
        ),
        Expr::Glob {
            expr,
            pattern,
            negated,
        } => format!(
            "{} {}GLOB {}",
            expression_sql_at(expr, precedence)?,
            if *negated { "NOT " } else { "" },
            expression_sql_at(pattern, precedence + 1)?
        ),
        Expr::Is {
            left,
            right,
            negated,
        } => format!(
            "{} IS {} {}",
            expression_sql_at(left, precedence)?,
            if *negated { "NOT" } else { "" },
            expression_sql_at(right, precedence + 1)?
        ),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let mut sql = "CASE".to_string();
            if let Some(expr) = operand {
                sql.push_str(&format!(" {}", expression_sql(expr)?));
            }
            for (when, then) in branches {
                sql.push_str(&format!(
                    " WHEN {} THEN {}",
                    expression_sql(when)?,
                    expression_sql(then)?
                ));
            }
            if let Some(expr) = else_expr {
                sql.push_str(&format!(" ELSE {}", expression_sql(expr)?));
            }
            sql.push_str(" END");
            sql
        }
        Expr::Cast { expr, to } => format!("CAST({} AS {})", expression_sql(expr)?, to.name()),
        Expr::Collate { expr, collation } => {
            format!("{} COLLATE {}", expression_sql(expr)?, collation.name())
        }
        _ => {
            return Err(Error::new(
                "CHECK requires a scalar expression without parameters or subqueries",
            ))
        }
    };
    Ok(if precedence < minimum_precedence {
        format!("({sql})")
    } else {
        sql
    })
}

fn visit_expr(expr: &mut Expr, table: &str, old: &str, new: &str, table_rename: bool) {
    match expr {
        Expr::Column {
            table: qualifier,
            name,
        } => {
            if table_rename {
                if qualifier
                    .as_ref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(old))
                {
                    *qualifier = Some(new.into());
                }
            } else if name.eq_ignore_ascii_case(old)
                && qualifier
                    .as_ref()
                    .is_none_or(|name| name.eq_ignore_ascii_case(table))
            {
                *name = new.into();
            }
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => visit_expr(expr, table, old, new, table_rename),
        Expr::Binary { left, right, .. } => {
            visit_expr(left, table, old, new, table_rename);
            visit_expr(right, table, old, new, table_rename);
        }
        Expr::Function { args, filter, .. } => {
            for arg in args {
                visit_expr(arg, table, old, new, table_rename);
            }
            if let Some(filter) = filter {
                visit_expr(filter, table, old, new, table_rename);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            for expr in [expr, low, high] {
                visit_expr(expr, table, old, new, table_rename);
            }
        }
        Expr::InList { expr, list, .. } => {
            visit_expr(expr, table, old, new, table_rename);
            for expr in list {
                visit_expr(expr, table, old, new, table_rename);
            }
        }
        Expr::Like { expr, pattern, .. } | Expr::Glob { expr, pattern, .. } => {
            visit_expr(expr, table, old, new, table_rename);
            visit_expr(pattern, table, old, new, table_rename);
        }
        Expr::Is { left, right, .. } => {
            visit_expr(left, table, old, new, table_rename);
            visit_expr(right, table, old, new, table_rename);
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            for expr in operand.iter_mut().chain(else_expr) {
                visit_expr(expr, table, old, new, table_rename);
            }
            for (when, then) in branches {
                visit_expr(when, table, old, new, table_rename);
                visit_expr(then, table, old, new, table_rename);
            }
        }
        _ => {}
    }
}
fn rename_list(columns: &mut [String], old: &str, new: &str) {
    for column in columns {
        if column.eq_ignore_ascii_case(old) {
            *column = new.into();
        }
    }
}
fn rename_constraint(
    constraint: &mut TableConstraint,
    own: bool,
    table: &str,
    old: &str,
    new: &str,
    table_rename: bool,
) {
    match constraint {
        TableConstraint::Named { constraint, .. } => {
            rename_constraint(constraint, own, table, old, new, table_rename)
        }
        TableConstraint::PrimaryKey { columns } | TableConstraint::Unique { columns }
            if own && !table_rename =>
        {
            rename_list(columns, old, new)
        }
        TableConstraint::Check { expr } if own => visit_expr(expr, table, old, new, table_rename),
        TableConstraint::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            ..
        } => {
            if own && !table_rename {
                rename_list(columns, old, new);
            }
            if table_rename && referenced_table.eq_ignore_ascii_case(old) {
                *referenced_table = new.into();
            } else if !table_rename && referenced_table.eq_ignore_ascii_case(table) {
                rename_list(referenced_columns, old, new);
            }
        }
        _ => {}
    }
}
pub(crate) fn guard_drop_column(cat: &Catalog, table: &str, column: &str) -> Result<()> {
    for (name, constraints) in cat.constraints.iter().chain(cat.temp.constraints.iter()) {
        for constraint in constraints {
            let own = name.eq_ignore_ascii_case(table);
            let used = match inner(constraint) {
                TableConstraint::PrimaryKey { columns } | TableConstraint::Unique { columns } => {
                    own && columns.iter().any(|name| name.eq_ignore_ascii_case(column))
                }
                TableConstraint::ForeignKey {
                    columns,
                    referenced_table,
                    referenced_columns,
                    ..
                } => {
                    (own && columns.iter().any(|name| name.eq_ignore_ascii_case(column)))
                        || (referenced_table.eq_ignore_ascii_case(table)
                            && parent_columns(cat, cat.get_table(table)?, referenced_columns)?
                                .iter()
                                .any(|name| name.eq_ignore_ascii_case(column)))
                }
                TableConstraint::Check { expr } if own => {
                    let mut todo = vec![expr];
                    let mut found = false;
                    while let Some(expr) = todo.pop() {
                        if matches!(expr,Expr::Column{name,..} if name.eq_ignore_ascii_case(column))
                        {
                            found = true;
                            break;
                        }
                        todo.extend(crate::validate::children(expr));
                    }
                    found
                }
                _ => false,
            };
            if used {
                return Err(Error::new(
                    "cannot drop a column used by a table constraint",
                ));
            }
        }
    }
    Ok(())
}
pub(crate) fn alter_metadata(
    cat: &mut Catalog,
    table: &str,
    action: &AlterTableAction,
    temporary: bool,
) -> Result<()> {
    let key = Catalog::bare_table_name(table);
    let constraints = if temporary {
        &mut cat.temp.constraints
    } else {
        &mut cat.constraints
    };
    match action {
        AlterTableAction::RenameTo(new) => {
            let new = new.to_ascii_lowercase();
            if let Some(found) = constraints.remove(&key) {
                constraints.insert(new.clone(), found);
            }
            for (name, constraints) in constraints.iter_mut() {
                for constraint in constraints {
                    rename_constraint(
                        constraint,
                        name.eq_ignore_ascii_case(&new),
                        table,
                        table,
                        &new,
                        true,
                    );
                }
            }
        }
        AlterTableAction::RenameColumn { old_name, new_name } => {
            for (name, constraints) in constraints.iter_mut() {
                for constraint in constraints {
                    rename_constraint(
                        constraint,
                        name.eq_ignore_ascii_case(table),
                        table,
                        old_name,
                        &new_name.to_ascii_lowercase(),
                        false,
                    );
                }
            }
        }
        AlterTableAction::AddConstrainedColumn {
            constraints: extra, ..
        } => constraints.entry(key).or_default().extend(extra.clone()),
        AlterTableAction::AddConstraint(constraint) => {
            constraints.entry(key).or_default().push(constraint.clone())
        }
        AlterTableAction::DropConstraint(name) => {
            let found = constraints.entry(key).or_default();
            let old = found.len();
            found.retain(|constraint|!matches!(constraint,TableConstraint::Named{name:found,..} if found.eq_ignore_ascii_case(name)));
            if old == found.len() {
                return Err(Error::new(format!("no such constraint: {name}")));
            }
        }
        _ => {}
    }
    Ok(())
}
