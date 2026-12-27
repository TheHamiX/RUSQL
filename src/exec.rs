//! Statement execution: DDL, DML and the SELECT pipeline.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::rc::Rc;

use crate::ast::ColumnDef;
use crate::ast::*;
use crate::catalog::{Catalog, IndexDef, Table};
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
    execute_stmt_depth(cat, stmt, bindings, query_limits, 0)
}

pub(crate) fn execute_stmt_depth(
    cat: &mut Catalog,
    stmt: &Statement,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
) -> Result<QueryResult> {
    crate::params::preflight(stmt, bindings)?;
    bindings.step(0)?;
    if let Statement::Pragma { name, argument } = stmt {
        if argument.is_some() && crate::pragma::is_setter(name) {
            return crate::pragma::set(cat, name, argument.as_ref(), bindings);
        }
    }
    let expanded = crate::query::expand_views(cat, stmt)?;
    let stmt = &expanded;
    if crate::query::is_read(stmt) {
        return crate::query::execute(cat, stmt, bindings, query_limits);
    }
    if let Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } = stmt {
        let recursive = matches!(stmt, Statement::WithRecursive { .. });
        let mut staged = cat.clone();
        let result =
            crate::query::with_definitions(cat, ctes, recursive, bindings, query_limits, |bound| {
                execute_stmt_depth(&mut staged, body, bound, query_limits, depth)
            });
        match result {
            Ok(result) => {
                *cat = staged;
                return Ok(result);
            }
            Err(error) if bindings.partial_statement() && !bindings.rollback_transaction() => {
                *cat = staged;
                return Err(error);
            }
            Err(error) => return Err(error),
        }
    }
    if !cat.constraints.is_empty()
        || !cat.temp.constraints.is_empty()
        || !cat.triggers.is_empty()
        || matches!(
            stmt,
            Statement::CreateConstrainedTable { .. }
                | Statement::AlterTable { .. }
                | Statement::CreateTableAs { .. }
        )
        || crate::query::contains_subquery(stmt)
    {
        let mut staged = cat.clone();
        let is_dml = matches!(
            stmt,
            Statement::Insert { .. }
                | Statement::InsertSelect { .. }
                | Statement::Update { .. }
                | Statement::Delete { .. }
        );
        let result = crate::query::with_catalog(cat, bindings, query_limits, |bound| {
            execute_raw(&mut staged, stmt, bound, query_limits, depth)
        });
        match result {
            Ok(result) => {
                if is_dml {
                    crate::constraints::apply_references_bound(cat, &mut staged, bindings)?;
                }
                crate::constraints::validate_local_bound(&staged, bindings)?;
                if !bindings.defer_constraints() {
                    crate::constraints::validate_catalog_bound(&staged, bindings)?;
                }
                *cat = staged;
                return Ok(result);
            }
            Err(error) if bindings.partial_statement() && !bindings.rollback_transaction() => {
                if is_dml {
                    let _ = crate::constraints::apply_references_bound(cat, &mut staged, bindings);
                }
                let _ = crate::constraints::validate_local_bound(&staged, bindings);
                if !bindings.defer_constraints() {
                    let _ = crate::constraints::validate_catalog_bound(&staged, bindings);
                }
                *cat = staged;
                return Err(error);
            }
            Err(error) => return Err(error),
        }
    }
    execute_raw(cat, stmt, bindings, query_limits, depth)
}

fn execute_raw(
    cat: &mut Catalog,
    stmt: &Statement,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
) -> Result<QueryResult> {
    let result = execute_raw_inner(cat, stmt, bindings, query_limits, depth);
    let changed =
        result.is_ok() || (bindings.partial_statement() && !bindings.rollback_transaction());
    if changed {
        match stmt {
            Statement::Insert { table, .. }
            | Statement::InsertSelect { table, .. }
            | Statement::Update { table, .. }
            | Statement::Delete { table, .. } => cat.invalidate_stats_for_dml(table),
            Statement::CreateTable { name, .. }
            | Statement::CreateConstrainedTable { name, .. }
            | Statement::CreateTableAs { name, .. }
            | Statement::DropTable { name, .. }
            | Statement::AlterTable { name, .. } => cat.invalidate_stats_for_table(name),
            Statement::CreateIndex { table, .. } => cat.invalidate_stats_for_table(table),
            Statement::DropIndex { name, table, .. } => match table {
                Some(table) => cat.invalidate_stats_for_table(table),
                None => cat.invalidate_stats_for_index(name),
            },
            _ => {}
        }
    }
    result
}

fn execute_raw_inner(
    cat: &mut Catalog,
    stmt: &Statement,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
) -> Result<QueryResult> {
    match stmt {
        Statement::CreateConstrainedTable {
            name,
            if_not_exists,
            columns,
            constraints,
            temporary,
        } => crate::constraints::create_table(
            cat,
            name,
            *if_not_exists,
            columns,
            constraints,
            *temporary,
        ),
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
            temporary,
        } => create_table_into(
            cat,
            name.clone(),
            *if_not_exists,
            columns.clone(),
            *temporary,
        ),
        Statement::CreateTableAs {
            name,
            if_not_exists,
            temporary,
            query,
        } => create_table_as(
            cat,
            name.clone(),
            *if_not_exists,
            *temporary,
            query,
            bindings,
            query_limits,
        ),
        Statement::DropTable { name, if_exists } => drop_table(cat, name.clone(), *if_exists),
        Statement::CreateView {
            name,
            if_not_exists,
            columns,
            query,
        } => create_view(cat, name, *if_not_exists, columns, query),
        Statement::DropView { name, if_exists } => drop_view(cat, name, *if_exists),
        Statement::CreateTrigger {
            name,
            if_not_exists,
            timing,
            event,
            table,
            when,
            body,
        } => create_trigger(
            cat,
            name,
            *if_not_exists,
            *timing,
            event.clone(),
            table,
            when.clone(),
            body.clone(),
            bindings,
        ),
        Statement::DropTrigger { name, if_exists } => drop_trigger(cat, name, *if_exists),
        Statement::Attach { path, name } => attach_database(cat, path, name),
        Statement::Detach { name } => detach_database(cat, name),
        Statement::Pragma { .. } => crate::query::execute(cat, stmt, bindings, query_limits),
        Statement::Analyze { table } => {
            crate::stats::analyze_catalog(cat, table.as_deref(), bindings)?;
            Ok(QueryResult::command("ANALYZE"))
        }
        Statement::Explain { .. } => crate::query::execute(cat, stmt, bindings, query_limits),
        Statement::CreateIndex {
            name,
            table,
            columns,
            keys,
            where_clause,
            unique,
            if_not_exists,
        } => create_index(
            cat,
            name.clone(),
            table.clone(),
            columns.clone(),
            keys.clone(),
            where_clause.clone(),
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
            or_conflict,
            on_conflict,
            returning,
        } => {
            if let Some(view) = cat.dml_view(table).cloned() {
                view_insert_values(
                    cat,
                    &view,
                    columns,
                    rows,
                    *or_conflict,
                    on_conflict.as_ref(),
                    returning,
                    bindings,
                    query_limits,
                    depth,
                )
            } else {
                insert_rows(
                    cat,
                    table,
                    columns,
                    rows,
                    bindings,
                    query_limits,
                    depth,
                    *or_conflict,
                    on_conflict.as_ref(),
                    returning,
                )
            }
        }
        Statement::InsertSelect {
            table,
            columns,
            query,
            or_conflict,
            on_conflict,
            returning,
        } => {
            if let Some(view) = cat.dml_view(table).cloned() {
                view_insert_select(
                    cat,
                    &view,
                    columns,
                    query,
                    *or_conflict,
                    on_conflict.as_ref(),
                    returning,
                    bindings,
                    query_limits,
                    depth,
                )
            } else {
                if let Some(clause) = on_conflict {
                    let target = cat.get_table(table)?;
                    let keys = crate::conflict::unique_keys(cat, target)?;
                    crate::conflict::resolve_upsert(target, &keys, clause, bindings)?;
                }
                let statement = crate::query::insert_statement(
                    cat,
                    table,
                    columns,
                    query,
                    bindings,
                    query_limits,
                    *or_conflict,
                    on_conflict.as_ref(),
                    returning,
                )?;
                let Statement::Insert {
                    rows,
                    on_conflict: expanded_conflict,
                    returning: expanded_returning,
                    ..
                } = statement
                else {
                    unreachable!()
                };
                insert_rows(
                    cat,
                    table,
                    columns,
                    &rows,
                    bindings,
                    query_limits,
                    depth,
                    *or_conflict,
                    expanded_conflict.as_ref(),
                    &expanded_returning,
                )
            }
        }
        Statement::Update {
            table,
            alias,
            assignments,
            from,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        } => {
            if let Some(view) = cat.dml_view(table).cloned() {
                view_update_rows(
                    cat,
                    &view,
                    alias,
                    assignments,
                    from,
                    where_clause,
                    order_by,
                    limit,
                    offset,
                    bindings,
                    query_limits,
                    depth,
                    returning,
                )
            } else {
                update_rows(
                    cat,
                    table,
                    alias,
                    assignments,
                    from,
                    where_clause,
                    order_by,
                    limit,
                    offset,
                    bindings,
                    query_limits,
                    depth,
                    returning,
                )
            }
        }
        Statement::Delete {
            table,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        } => {
            if let Some(view) = cat.dml_view(table).cloned() {
                view_delete_rows(
                    cat,
                    &view,
                    where_clause,
                    order_by,
                    limit,
                    offset,
                    bindings,
                    query_limits,
                    depth,
                    returning,
                )
            } else {
                delete_rows(
                    cat,
                    table,
                    where_clause,
                    order_by,
                    limit,
                    offset,
                    bindings,
                    query_limits,
                    depth,
                    returning,
                )
            }
        }
        Statement::Values { .. } => crate::query::execute(cat, stmt, bindings, query_limits),
        Statement::Select(_)
        | Statement::CompoundSelect(_)
        | Statement::With { .. }
        | Statement::WithRecursive { .. }
        | Statement::Derived(_) => crate::query::execute(cat, stmt, bindings, query_limits),
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::ReleaseSavepoint(_)
        | Statement::RollbackTo(_) => {
            Err(Error::new("transaction statement handled by the database"))
        }
    }
}

pub(crate) fn create_table_into(
    cat: &mut Catalog,
    name: String,
    if_not_exists: bool,
    mut columns: Vec<ColumnDef>,
    temporary: bool,
) -> Result<QueryResult> {
    let label = Catalog::bare_table_name(&name);
    let label = label.as_str();
    if label.is_empty() {
        return Err(Error::new("table name cannot be empty"));
    }
    if temporary {
        if cat.temp.tables.contains_key(label) {
            if if_not_exists {
                return Ok(QueryResult::command("CREATE TABLE"));
            }
            return Err(Error::new(format!("table '{name}' already exists")));
        }
    } else {
        if cat.views.contains_key(label) {
            return Err(Error::new(format!("view '{name}' already exists")));
        }
        if cat.tables.contains_key(label) {
            if if_not_exists {
                return Ok(QueryResult::command("CREATE TABLE"));
            }
            return Err(Error::new(format!("table '{name}' already exists")));
        }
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
        if c.autoincrement && (!c.primary_key || c.data_type != crate::value::DataType::Integer) {
            return Err(Error::new(
                "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY column",
            ));
        }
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
        name: label.to_string(),
        columns: columns.clone(),
        rows: Vec::new(),
        indexes: BTreeMap::new(),
    };
    for c in columns.iter().filter(|c| c.unique || c.primary_key) {
        let iname = format!("{label}_{}_uniq", c.name);
        table.indexes.insert(
            iname.clone(),
            IndexDef {
                name: iname,
                columns: vec![c.name.clone()],
                unique: true,
                map: BTreeMap::new(),
                keys: vec![crate::catalog::IndexKey {
                    expr: Expr::Column {
                        table: None,
                        name: c.name.clone(),
                    },
                    collation: c.collation.unwrap_or_default(),
                }],
                where_clause: None,
            },
        );
    }
    if temporary {
        cat.temp.tables.insert(label.to_string(), table);
    } else {
        cat.tables.insert(label.to_string(), table);
    }
    Ok(QueryResult::command("CREATE TABLE"))
}

pub(crate) fn create_table_as(
    cat: &mut Catalog,
    name: String,
    if_not_exists: bool,
    temporary: bool,
    query: &Statement,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
) -> Result<QueryResult> {
    let label = Catalog::bare_table_name(&name);
    if label.is_empty() {
        return Err(Error::new("table name cannot be empty"));
    }
    if temporary {
        if cat.temp.tables.contains_key(&label) {
            if if_not_exists {
                return Ok(QueryResult::command("CREATE TABLE"));
            }
            return Err(Error::new(format!("table '{name}' already exists")));
        }
    } else {
        if cat.views.contains_key(&label) {
            return Err(Error::new(format!("view '{name}' already exists")));
        }
        if cat.tables.contains_key(&label) {
            if if_not_exists {
                return Ok(QueryResult::command("CREATE TABLE"));
            }
            return Err(Error::new(format!("table '{name}' already exists")));
        }
    }
    if !crate::query::is_read(query) {
        return Err(Error::new("CREATE TABLE AS requires a read query"));
    }
    let result = match bindings.disk_context() {
        Some(context) => context.select_into_temp(query, bindings)?,
        None => crate::query::execute(cat, query, bindings, query_limits)?,
    };
    let QueryResult::Select { columns, mut rows } = result else {
        return Err(Error::new("CREATE TABLE AS requires a read query"));
    };
    if columns.is_empty() {
        return Err(Error::new("CREATE TABLE AS needs at least one column"));
    }
    let mut seen = HashSet::new();
    let mut names = Vec::with_capacity(columns.len());
    for column in &columns {
        let key = column.to_ascii_lowercase();
        if key.is_empty() {
            return Err(Error::new("column name cannot be empty"));
        }
        if !seen.insert(key.clone()) {
            return Err(Error::new(format!("duplicate column name: {column}")));
        }
        names.push(key);
    }
    let execution = bindings.execution_limits();
    execution.check_rows(rows.len(), "output")?;
    let mut output_bytes = 0usize;
    for row in &rows {
        execution.charge_bytes(&mut output_bytes, row_bytes(row), "output")?;
    }
    let static_types = ctas_static_types(cat, query, bindings, columns.len());
    let mut defs = Vec::with_capacity(names.len());
    for (index, column) in names.iter().enumerate() {
        let row_type = ctas_row_type(&rows, index);
        let data_type = static_types
            .as_ref()
            .and_then(|types| types.get(index).copied().flatten())
            .or(row_type)
            .unwrap_or(crate::value::DataType::Text);
        for row in &mut rows {
            if let Some(value) = row.get_mut(index) {
                *value = value.coerce_to(data_type)?;
            }
        }
        defs.push(ColumnDef {
            name: column.clone(),
            data_type,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
            autoincrement: false,
            collation: None,
            hidden: false,
        });
    }
    let mut table = Table {
        name: label.clone(),
        columns: defs,
        rows,
        indexes: BTreeMap::new(),
    };
    table.rebuild_indexes()?;
    if temporary {
        cat.temp.tables.insert(label, table);
    } else {
        cat.tables.insert(label, table);
    }
    Ok(QueryResult::command("CREATE TABLE"))
}

fn value_data_type(value: &Value) -> Option<crate::value::DataType> {
    Some(match value {
        Value::Null => return None,
        Value::Boolean(_) => crate::value::DataType::Boolean,
        Value::Integer(_) => crate::value::DataType::Integer,
        Value::Real(_) => crate::value::DataType::Real,
        Value::Text(_) => crate::value::DataType::Text,
        Value::Blob(_) => crate::value::DataType::Blob,
    })
}

/// Per-column runtime inference for CREATE TABLE AS. Once incompatible
/// types have been observed, later values cannot undo that decision.
#[derive(Clone, Copy, Default)]
pub(crate) enum InferredType {
    #[default]
    Empty,
    Known(crate::value::DataType),
    Mixed,
}
impl InferredType {
    pub(crate) fn observe(&mut self, value: &Value) {
        use crate::value::DataType::{Integer, Real};
        let Some(ty) = value_data_type(value) else {
            return;
        };
        *self = match (*self, ty) {
            (Self::Empty, _) => Self::Known(ty),
            (Self::Known(old), _) if old == ty => *self,
            (Self::Known(Integer), Real) | (Self::Known(Real), Integer) => Self::Known(Real),
            _ => Self::Mixed,
        };
    }
    pub(crate) fn finish(self) -> Option<crate::value::DataType> {
        match self {
            Self::Known(ty) => Some(ty),
            Self::Empty | Self::Mixed => None,
        }
    }
}

fn ctas_row_type(rows: &[Row], index: usize) -> Option<crate::value::DataType> {
    let mut found = InferredType::default();
    for value in rows.iter().filter_map(|row| row.get(index)) {
        found.observe(value);
        if matches!(found, InferredType::Mixed) {
            break;
        }
    }
    found.finish()
}

pub(crate) fn ctas_static_types(
    cat: &Catalog,
    query: &Statement,
    bindings: &Bindings<'_>,
    width: usize,
) -> Option<Vec<Option<crate::value::DataType>>> {
    fn table_label(name: &str, alias: &Option<String>) -> String {
        crate::query::table_label(name, alias)
    }
    struct Source {
        label: String,
        columns: Vec<ColumnDef>,
        json: bool,
    }
    impl Source {
        fn static_type(&self, column: &ColumnDef) -> Option<crate::value::DataType> {
            // These JSON fields may contain an integer, real, text, blob or NULL.
            // Infer their types from the result like a scalar json_extract call.
            if self.json && matches!(column.name.as_str(), "key" | "value" | "atom") {
                None
            } else {
                Some(column.data_type)
            }
        }
    }
    fn source_columns(
        cat: &Catalog,
        bindings: &Bindings<'_>,
        name: &str,
        args: Option<&[Expr]>,
    ) -> Option<Vec<ColumnDef>> {
        crate::query::source_table(cat, bindings, name, args)
            .ok()
            .map(|table| table.columns.clone())
    }
    fn select_types(
        cat: &Catalog,
        bindings: &Bindings<'_>,
        select: &Select,
        sources: &mut Vec<Source>,
    ) -> Option<Vec<Option<crate::value::DataType>>> {
        if let Some(from) = &select.from {
            let base = source_columns(cat, bindings, &from.name, from.arguments.as_deref())?;
            sources.push(Source {
                label: table_label(&from.name, &from.alias),
                columns: base,
                json: from.arguments.is_some(),
            });
            for join in &from.joins {
                let columns =
                    source_columns(cat, bindings, &join.table, join.arguments.as_deref())?;
                sources.push(Source {
                    label: table_label(&join.table, &join.alias),
                    columns,
                    json: join.arguments.is_some(),
                });
            }
        }
        fn column_type(
            expr: &Expr,
            sources: &[Source],
            bindings: &Bindings<'_>,
        ) -> Option<crate::value::DataType> {
            match expr {
                Expr::Literal(value) => value_data_type(value),
                Expr::Parameter(parameter) => value_data_type(bindings.get(parameter.slot).ok()?),
                Expr::Column { table, name } => {
                    let mut found = None;
                    for source in sources {
                        if table.as_ref().is_some_and(|wanted| {
                            !crate::eval::table_label_matches(&source.label, wanted)
                        }) {
                            continue;
                        }
                        let Some(column) = source
                            .columns
                            .iter()
                            .find(|column| column.name.eq_ignore_ascii_case(name))
                        else {
                            continue;
                        };
                        if found.replace(source.static_type(column)?).is_some() && table.is_none() {
                            return None;
                        }
                    }
                    found
                }
                Expr::Cast { to, .. } => Some(*to),
                Expr::Collate { expr, .. } => column_type(expr, sources, bindings),
                Expr::Unary { op, expr } => match op {
                    UnaryOp::Not => Some(crate::value::DataType::Boolean),
                    UnaryOp::Neg | UnaryOp::BitNot => column_type(expr, sources, bindings),
                },
                Expr::IsNull { .. }
                | Expr::Between { .. }
                | Expr::InList { .. }
                | Expr::Like { .. }
                | Expr::Glob { .. }
                | Expr::Is { .. }
                | Expr::Exists(_)
                | Expr::InSubquery { .. } => Some(crate::value::DataType::Boolean),
                Expr::Binary { left, op, right } => match op {
                    BinaryOp::Concat | BinaryOp::JsonArrow => Some(crate::value::DataType::Text),
                    BinaryOp::JsonArrowText => None,
                    BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Mod => {
                        let left = column_type(left, sources, bindings)?;
                        let right = column_type(right, sources, bindings)?;
                        if left == crate::value::DataType::Real
                            || right == crate::value::DataType::Real
                        {
                            Some(crate::value::DataType::Real)
                        } else {
                            Some(left)
                        }
                    }
                    BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::Shl | BinaryOp::Shr => {
                        Some(crate::value::DataType::Integer)
                    }
                    _ => Some(crate::value::DataType::Boolean),
                },
                Expr::Function { name, args, .. } => match name.as_str() {
                    "count"
                    | "length"
                    | "instr"
                    | "unicode"
                    | "json_array_length"
                    | "json_valid"
                    | "json_error_position"
                    | "unixepoch" => Some(crate::value::DataType::Integer),
                    "avg" | "total" | "round" | "sqrt" | "power" | "sign" | "julianday" => {
                        Some(crate::value::DataType::Real)
                    }
                    "sum" | "min" | "max" | "abs" | "mod" | "coalesce" | "ifnull" | "nullif"
                    | "iif" | "if" => args
                        .iter()
                        .filter_map(|arg| column_type(arg, sources, bindings))
                        .next(),
                    "lower" | "upper" | "trim" | "ltrim" | "rtrim" | "substr" | "substring"
                    | "replace" | "hex" | "quote" | "printf" | "format" | "concat"
                    | "concat_ws" | "typeof" | "char" | "date" | "time" | "datetime"
                    | "strftime" | "timediff" | "json" | "json_array" | "json_object"
                    | "json_insert" | "json_replace" | "json_set" | "json_remove"
                    | "json_patch" | "json_pretty" | "json_quote" | "json_type"
                    | "json_array_insert" | "json_group_array" | "json_group_object"
                    | "group_concat" | "string_agg" => Some(crate::value::DataType::Text),
                    "jsonb" | "jsonb_array" | "jsonb_object" | "jsonb_insert" | "jsonb_replace"
                    | "jsonb_set" | "jsonb_remove" | "jsonb_patch" | "jsonb_array_insert"
                    | "jsonb_group_array" | "jsonb_group_object" => {
                        Some(crate::value::DataType::Blob)
                    }
                    _ => None,
                },
                Expr::Case {
                    branches,
                    else_expr,
                    ..
                } => {
                    let mut found = None;
                    for (_, value) in branches {
                        let ty = column_type(value, sources, bindings);
                        if let Some(ty) = ty {
                            match found {
                                None => found = Some(ty),
                                Some(old) if old == ty => {}
                                Some(_) => return None,
                            }
                        }
                    }
                    if let Some(value) = else_expr {
                        let ty = column_type(value, sources, bindings);
                        if let Some(ty) = ty {
                            match found {
                                None => found = Some(ty),
                                Some(old) if old == ty => {}
                                Some(_) => return None,
                            }
                        }
                    }
                    found
                }
                Expr::ScalarSubquery(_) => None,
                Expr::Window(_) => None,
                Expr::Star => None,
            }
        }
        let mut out = Vec::new();
        for item in &select.projections {
            match item {
                SelectItem::Star => {
                    if sources.is_empty() {
                        return None;
                    }
                    for source in sources.iter() {
                        for column in &source.columns {
                            if !column.hidden {
                                out.push(source.static_type(column));
                            }
                        }
                    }
                }
                SelectItem::QualifiedStar(qualifier) => {
                    let mut found = false;
                    for source in sources.iter() {
                        if crate::eval::table_label_matches(&source.label, qualifier) {
                            found = true;
                            for column in &source.columns {
                                if !column.hidden {
                                    out.push(source.static_type(column));
                                }
                            }
                        }
                    }
                    if !found {
                        return None;
                    }
                }
                SelectItem::Expr { expr, .. } => {
                    out.push(column_type(expr, sources, bindings));
                }
            }
        }
        Some(out)
    }
    let types = match query {
        Statement::Derived(inner) => return ctas_static_types(cat, inner, bindings, width),
        Statement::Select(select) => {
            let mut sources = Vec::new();
            select_types(cat, bindings, select, &mut sources)?
        }
        Statement::CompoundSelect(compound) => {
            let first = compound.operands.first()?;
            let mut sources = Vec::new();
            select_types(cat, bindings, first, &mut sources)?
        }
        Statement::Values { rows, .. } => {
            let first = rows.first()?;
            first
                .iter()
                .map(|expr| match expr {
                    Expr::Literal(value) => value_data_type(value),
                    Expr::Parameter(parameter) => {
                        value_data_type(bindings.get(parameter.slot).ok()?)
                    }
                    Expr::Cast { to, .. } => Some(*to),
                    Expr::Collate { expr, .. } => match expr.as_ref() {
                        Expr::Literal(value) => value_data_type(value),
                        Expr::Parameter(parameter) => {
                            value_data_type(bindings.get(parameter.slot).ok()?)
                        }
                        Expr::Cast { to, .. } => Some(*to),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        }
        _ => return None,
    };
    if types.len() != width {
        return None;
    }
    Some(types)
}

fn create_view(
    cat: &mut Catalog,
    name: &str,
    if_not_exists: bool,
    columns: &[String],
    query: &Statement,
) -> Result<QueryResult> {
    let key = name.to_ascii_lowercase();
    if key.is_empty() {
        return Err(Error::new("view name cannot be empty"));
    }
    if cat.tables.contains_key(&key) {
        return Err(Error::new(format!("table '{name}' already exists")));
    }
    if cat.views.contains_key(&key) {
        if if_not_exists {
            return Ok(QueryResult::command("CREATE VIEW"));
        }
        return Err(Error::new(format!("view '{name}' already exists")));
    }
    if !crate::query::is_read(query) {
        return Err(Error::new("view definition must be a read query"));
    }
    if columns
        .iter()
        .enumerate()
        .any(|(i, c)| c.is_empty() || columns[..i].iter().any(|o| o.eq_ignore_ascii_case(c)))
    {
        return Err(Error::new("duplicate or empty view column"));
    }
    let mut query = query.clone();
    if let Statement::Derived(inner) = query {
        query = *inner;
    }
    cat.views.insert(
        key.clone(),
        crate::catalog::ViewDef {
            name: key,
            columns: columns.to_vec(),
            query: Box::new(query),
        },
    );
    Ok(QueryResult::command("CREATE VIEW"))
}

fn drop_view(cat: &mut Catalog, name: &str, if_exists: bool) -> Result<QueryResult> {
    let key = name.to_ascii_lowercase();
    if cat.views.remove(&key).is_none() {
        if if_exists {
            return Ok(QueryResult::command("DROP VIEW"));
        }
        return Err(Error::new(format!("no such view: {name}")));
    }
    cat.triggers
        .retain(|_, trigger| !trigger.table.eq_ignore_ascii_case(&key));
    Ok(QueryResult::command("DROP VIEW"))
}

fn drop_table(cat: &mut Catalog, name: String, if_exists: bool) -> Result<QueryResult> {
    let key = name.to_ascii_lowercase();
    let temporary = Catalog::temp_qualified(&key).is_some()
        || (Catalog::main_qualified(&key).is_none() && cat.temp.tables.contains_key(&key));
    if temporary {
        let label = Catalog::bare_table_name(&key);
        if cat.temp.tables.contains_key(&label) {
            crate::constraints::guard_drop_table(cat, &label)?;
        }
        if cat.temp.tables.remove(&label).is_none() {
            if if_exists {
                return Ok(QueryResult::command("DROP TABLE"));
            }
            return Err(Error::new(format!("no such table: {name}")));
        }
        cat.temp.constraints.remove(&label);
        cat.temp.autoincrement.remove(&label);
        return Ok(QueryResult::command("DROP TABLE"));
    }
    let label = Catalog::bare_table_name(&key);
    if cat.tables.contains_key(&label) {
        crate::constraints::guard_drop_table(cat, &label)?;
    }
    if cat.tables.remove(&label).is_none() {
        if if_exists {
            return Ok(QueryResult::command("DROP TABLE"));
        }
        return Err(Error::new(format!("no such table: {name}")));
    }
    cat.constraints.remove(&label);
    cat.autoincrement.remove(&label);
    cat.triggers.retain(|_, trigger| trigger.table != label);
    Ok(QueryResult::command("DROP TABLE"))
}

#[allow(clippy::too_many_arguments)]
fn create_index(
    cat: &mut Catalog,
    name: String,
    table: String,
    columns: Vec<String>,
    keys: Vec<Expr>,
    where_clause: Option<Expr>,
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
    let index =
        crate::index::compile_index(t, &iname, &columns, &keys, unique, where_clause, bindings)?;
    t.indexes.insert(iname, index);
    Ok(QueryResult::command("CREATE INDEX"))
}

#[allow(clippy::too_many_arguments)]
fn create_trigger(
    cat: &mut Catalog,
    name: &str,
    if_not_exists: bool,
    timing: TriggerTiming,
    event: TriggerEvent,
    table: &str,
    when: Option<Expr>,
    body: Vec<Statement>,
    bindings: &Bindings<'_>,
) -> Result<QueryResult> {
    let def = crate::catalog::trigger_from_create(name, timing, event, table, when, body)?;
    if cat.triggers.contains_key(&def.name) {
        if if_not_exists {
            return Ok(QueryResult::command("CREATE TRIGGER"));
        }
        return Err(Error::new(format!("trigger '{}' already exists", name)));
    }
    if cat.table_is_temp(&def.table) {
        return Err(Error::new("triggers on temporary tables are not supported"));
    }
    let key = def.table.to_ascii_lowercase();
    let columns = if let Some(view) = cat.views.get(&key).cloned() {
        if def.timing != TriggerTiming::InsteadOf {
            let label = match def.timing {
                TriggerTiming::Before => "BEFORE",
                TriggerTiming::After => "AFTER",
                TriggerTiming::InsteadOf => unreachable!(),
            };
            return Err(Error::new(format!(
                "cannot create {label} trigger on view '{}'",
                view.name
            )));
        }
        view_columns(cat, &view, bindings)?
    } else if let Some(target) = cat.tables.get(&key).cloned() {
        if def.timing == TriggerTiming::InsteadOf {
            return Err(Error::new(format!(
                "cannot create INSTEAD OF trigger on table '{}'",
                target.name
            )));
        }
        target.columns
    } else if def.timing == TriggerTiming::InsteadOf {
        return Err(Error::new(format!("no such view: {}", def.table)));
    } else {
        return Err(Error::new(format!("no such table: {}", def.table)));
    };
    if let TriggerEvent::Update(columns_of) = &def.event {
        for column in columns_of {
            if !columns
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(column))
            {
                return Err(Error::new(format!("no such column: {column}")));
            }
        }
    }
    if def.body.iter().any(crate::returning::has_returning) {
        return Err(Error::new("RETURNING is not supported in triggers"));
    }
    for stmt in &def.body {
        if !matches!(
            stmt,
            Statement::Insert { .. }
                | Statement::InsertSelect { .. }
                | Statement::Update { .. }
                | Statement::Delete { .. }
        ) {
            return Err(Error::new(
                "trigger body supports INSERT, UPDATE and DELETE",
            ));
        }
    }
    if let Some(when) = &def.when {
        let scope = trigger_scope(&columns, None, None);
        validate::expression(when, &scope, false, bindings)?;
    }
    cat.triggers.insert(def.name.clone(), def);
    Ok(QueryResult::command("CREATE TRIGGER"))
}

fn drop_trigger(cat: &mut Catalog, name: &str, if_exists: bool) -> Result<QueryResult> {
    let key = name.to_ascii_lowercase();
    if cat.triggers.remove(&key).is_none() && !if_exists {
        return Err(Error::new(format!("no such trigger: {name}")));
    }
    Ok(QueryResult::command("DROP TRIGGER"))
}

fn attach_database(cat: &mut Catalog, path: &str, name: &str) -> Result<QueryResult> {
    let key = name.to_ascii_lowercase();
    if key.is_empty() {
        return Err(Error::new("database name cannot be empty"));
    }
    if key == "main" || key == "temp" {
        return Err(Error::new(format!("cannot attach database as {name}")));
    }
    if cat.attached.contains_key(&key) {
        return Err(Error::new(format!("database {name} is already attached")));
    }
    if cat.tables.contains_key(&key) || cat.views.contains_key(&key) {
        return Err(Error::new(format!(
            "database name {name} conflicts with an existing table or view"
        )));
    }
    let file = std::path::PathBuf::from(path);
    let (loaded, writable) = if file.exists() {
        match Catalog::load_from(&file) {
            Ok(catalog) => (catalog, true),
            Err(catalog_error) => match crate::v2::disk::attached_catalog_from_paged(&file) {
                Ok(catalog) => (catalog, false),
                Err(_) => return Err(catalog_error),
            },
        }
    } else {
        (Catalog::default(), true)
    };
    cat.attached.insert(key.clone(), loaded);
    cat.attached_files.insert(key, (file, writable));
    Ok(QueryResult::command("ATTACH"))
}

fn detach_database(cat: &mut Catalog, name: &str) -> Result<QueryResult> {
    let key = name.to_ascii_lowercase();
    if cat.attached.remove(&key).is_none() {
        return Err(Error::new(format!("no such database: {name}")));
    }
    cat.attached_files.remove(&key);
    Ok(QueryResult::command("DETACH"))
}

pub(crate) fn trigger_scope(columns: &[ColumnDef], old: Option<&Row>, new: Option<&Row>) -> Scope {
    let mut entries = Vec::new();
    for (label, row) in [("old", old), ("new", new)] {
        let Some(row) = row else {
            continue;
        };
        let table: Rc<str> = Rc::from(label);
        for (column, value) in columns.iter().zip(row.iter()) {
            entries.push((
                table.clone(),
                Rc::from(column.name.as_str()),
                value.clone(),
                column.collation.unwrap_or_default(),
            ));
        }
    }
    if old.is_none() {
        let table: Rc<str> = Rc::from("old");
        for column in columns {
            entries.push((
                table.clone(),
                Rc::from(column.name.as_str()),
                Value::Null,
                column.collation.unwrap_or_default(),
            ));
        }
    }
    if new.is_none() {
        let table: Rc<str> = Rc::from("new");
        for column in columns {
            entries.push((
                table.clone(),
                Rc::from(column.name.as_str()),
                Value::Null,
                column.collation.unwrap_or_default(),
            ));
        }
    }
    Scope { entries }
}

fn trigger_event_matches(
    trigger: &TriggerEvent,
    event: &TriggerEvent,
    changed: Option<&[String]>,
) -> bool {
    match (trigger, event) {
        (TriggerEvent::Insert, TriggerEvent::Insert)
        | (TriggerEvent::Delete, TriggerEvent::Delete) => true,
        (TriggerEvent::Update(columns), TriggerEvent::Update(_)) => {
            columns.is_empty()
                || columns.iter().any(|column| {
                    changed.is_none_or(|names| {
                        names.iter().any(|name| name.eq_ignore_ascii_case(column))
                    })
                })
        }
        _ => false,
    }
}

pub(crate) fn matching_triggers(
    cat: &Catalog,
    table: &str,
    timing: TriggerTiming,
    event: TriggerEvent,
    changed: Option<&[String]>,
) -> Vec<crate::catalog::TriggerDef> {
    if cat.table_is_temp(table) {
        return Vec::new();
    }
    let table = Catalog::bare_table_name(table);
    cat.triggers
        .values()
        .filter(|trigger| {
            trigger.timing == timing
                && trigger.table.eq_ignore_ascii_case(&table)
                && trigger_event_matches(&trigger.event, &event, changed)
        })
        .cloned()
        .collect()
}

/// INSTEAD OF triggers matching a view event and, for UPDATE OF, changed columns.
pub(crate) fn matching_view_triggers(
    cat: &Catalog,
    view: &str,
    event: TriggerEvent,
    changed: Option<&[String]>,
) -> Vec<crate::catalog::TriggerDef> {
    let view = Catalog::bare_table_name(view);
    cat.triggers
        .values()
        .filter(|trigger| {
            trigger.timing == TriggerTiming::InsteadOf
                && trigger.table.eq_ignore_ascii_case(&view)
                && trigger_event_matches(&trigger.event, &event, changed)
        })
        .cloned()
        .collect()
}

/// Whether a view has any INSTEAD OF trigger accepting the event kind.
pub(crate) fn view_has_instead_trigger(cat: &Catalog, view: &str, event: &TriggerEvent) -> bool {
    let view = Catalog::bare_table_name(view);
    cat.triggers.values().any(|trigger| {
        trigger.timing == TriggerTiming::InsteadOf
            && trigger.table.eq_ignore_ascii_case(&view)
            && matches!(
                (&trigger.event, event),
                (TriggerEvent::Insert, TriggerEvent::Insert)
                    | (TriggerEvent::Delete, TriggerEvent::Delete)
                    | (TriggerEvent::Update(_), TriggerEvent::Update(_))
            )
    })
}

#[allow(clippy::too_many_arguments)]
fn fire_triggers(
    cat: &mut Catalog,
    triggers: &[crate::catalog::TriggerDef],
    columns: &[ColumnDef],
    old: Option<&Row>,
    new: Option<&Row>,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
) -> Result<()> {
    if triggers.is_empty() {
        return Ok(());
    }
    if depth >= 64 {
        return Err(Error::new("trigger recursion depth exceeded"));
    }
    for trigger in triggers {
        let scope = trigger_scope(columns, old, new);
        if let Some(when) = &trigger.when {
            validate::expression(when, &scope, false, bindings)?;
            let value = eval_expr_bound(when, &scope, None, bindings)?;
            if !sql_truthy(&value)? {
                continue;
            }
        }
        for statement in &trigger.body {
            let snapshot = cat.clone();
            crate::query::with_catalog(&snapshot, bindings, query_limits, |bound| {
                crate::query::with_outer(bound, Some(&scope), false, |outer_bound| {
                    execute_stmt_depth(cat, statement, outer_bound, query_limits, depth + 1)
                })
            })?;
        }
    }
    Ok(())
}

/// Resolve view output columns for INSTEAD OF triggers and view DML.
pub(crate) fn view_columns(
    cat: &Catalog,
    view: &crate::catalog::ViewDef,
    bindings: &Bindings<'_>,
) -> Result<Vec<ColumnDef>> {
    let expanded = crate::query::expand_views(cat, &view.query)?;
    let names = crate::query::with_catalog(cat, bindings, QueryLimits::default(), |bound| {
        crate::query::schema(&expanded, bound)
    })?;
    let names = if view.columns.is_empty() {
        names
    } else {
        if view.columns.len() != names.len() {
            return Err(Error::new(format!(
                "view '{}' has {} columns but its query returns {}",
                view.name,
                view.columns.len(),
                names.len()
            )));
        }
        view.columns.clone()
    };
    let mut seen = HashSet::new();
    let mut columns = Vec::with_capacity(names.len());
    for name in names {
        if name.is_empty() {
            return Err(Error::new("view column name cannot be empty"));
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(Error::new(format!("duplicate view column: {name}")));
        }
        columns.push(ColumnDef {
            name,
            data_type: crate::value::DataType::Text,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
            autoincrement: false,
            collation: None,
            hidden: false,
        });
    }
    Ok(columns)
}

pub(crate) fn view_table(view: &crate::catalog::ViewDef, columns: Vec<ColumnDef>) -> Table {
    Table {
        name: view.name.clone(),
        columns,
        rows: Vec::new(),
        indexes: BTreeMap::new(),
    }
}

pub(crate) fn view_select_statement(view: &crate::catalog::ViewDef) -> Statement {
    Statement::Select(Box::new(Select {
        distinct: false,
        projections: vec![SelectItem::Star],
        from: Some(TableRef {
            name: view.name.clone(),
            arguments: None,
            alias: None,
            joins: Vec::new(),
        }),
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
    }))
}

pub(crate) fn view_column_positions(columns: &[ColumnDef], names: &[String]) -> Result<Vec<usize>> {
    if names.is_empty() {
        return Ok((0..columns.len()).collect());
    }
    let mut seen = HashSet::new();
    let mut resolved = Vec::with_capacity(names.len());
    for name in names {
        let position = columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| Error::new(format!("no such column: {name}")))?;
        if !seen.insert(position) {
            return Err(Error::new(format!("duplicate column: {name}")));
        }
        resolved.push(position);
    }
    Ok(resolved)
}

#[allow(clippy::too_many_arguments)]
fn view_insert_values(
    cat: &mut Catalog,
    view: &crate::catalog::ViewDef,
    columns: &[String],
    value_rows: &[Vec<Expr>],
    or_conflict: Option<ConflictAlgorithm>,
    on_conflict: Option<&OnConflict>,
    returning: &[SelectItem],
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
) -> Result<QueryResult> {
    if or_conflict.is_some() || on_conflict.is_some() {
        return Err(Error::new("conflict clauses are not supported on views"));
    }
    if depth >= 64 && view_has_instead_trigger(cat, &view.name, &TriggerEvent::Insert) {
        return Err(Error::new("trigger recursion depth exceeded"));
    }
    let view_columns = view_columns(cat, view, bindings)?;
    if !view_has_instead_trigger(cat, &view.name, &TriggerEvent::Insert) {
        return Err(Error::new(format!(
            "cannot modify view '{}' because it is a view",
            view.name
        )));
    }
    let positions = view_column_positions(&view_columns, columns)?;
    let empty = Scope::default();
    let mut new_rows = Vec::with_capacity(value_rows.len());
    for exprs in value_rows {
        bindings.step(1)?;
        if exprs.len() != positions.len() {
            return Err(Error::new(format!(
                "INSERT has {} values but {} columns",
                exprs.len(),
                positions.len()
            )));
        }
        let mut row = vec![Value::Null; view_columns.len()];
        for (expr, &position) in exprs.iter().zip(positions.iter()) {
            validate::expression(expr, &empty, false, bindings)?;
            row[position] = eval_expr_bound(expr, &empty, None, bindings)?;
        }
        new_rows.push(row);
    }
    view_insert_finish(
        cat,
        view,
        &view_columns,
        new_rows,
        returning,
        bindings,
        query_limits,
        depth,
    )
}

#[allow(clippy::too_many_arguments)]
fn view_insert_select(
    cat: &mut Catalog,
    view: &crate::catalog::ViewDef,
    columns: &[String],
    query: &Statement,
    or_conflict: Option<ConflictAlgorithm>,
    on_conflict: Option<&OnConflict>,
    returning: &[SelectItem],
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
) -> Result<QueryResult> {
    if or_conflict.is_some() || on_conflict.is_some() {
        return Err(Error::new("conflict clauses are not supported on views"));
    }
    let view_columns = view_columns(cat, view, bindings)?;
    if !view_has_instead_trigger(cat, &view.name, &TriggerEvent::Insert) {
        return Err(Error::new(format!(
            "cannot modify view '{}' because it is a view",
            view.name
        )));
    }
    let positions = view_column_positions(&view_columns, columns)?;
    let source_rows =
        crate::query::insert_source_rows(cat, query, bindings, query_limits, positions.len())?;
    let mut new_rows = Vec::with_capacity(source_rows.len());
    for source in source_rows {
        let mut row = vec![Value::Null; view_columns.len()];
        for (&position, value) in positions.iter().zip(source) {
            row[position] = value;
        }
        new_rows.push(row);
    }
    view_insert_finish(
        cat,
        view,
        &view_columns,
        new_rows,
        returning,
        bindings,
        query_limits,
        depth,
    )
}

#[allow(clippy::too_many_arguments)]
fn view_insert_finish(
    cat: &mut Catalog,
    view: &crate::catalog::ViewDef,
    view_columns: &[ColumnDef],
    new_rows: Vec<Row>,
    returning: &[SelectItem],
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
) -> Result<QueryResult> {
    let table = view_table(view, view_columns.to_vec());
    let returning_plan = if returning.is_empty() {
        None
    } else {
        Some(crate::returning::ReturningPlan::compile(
            &table, returning, bindings,
        )?)
    };
    let triggers = matching_view_triggers(cat, &view.name, TriggerEvent::Insert, None);
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    let mut affected = 0usize;
    for row in &new_rows {
        bindings.step(1)?;
        fire_triggers(
            cat,
            &triggers,
            view_columns,
            None,
            Some(row),
            bindings,
            query_limits,
            depth,
        )?;
        if let Some(plan) = &returning_plan {
            plan.evaluate(&table, row, bindings, &mut returned_rows, &mut output_bytes)?;
        }
        affected += 1;
    }
    if let Some(plan) = returning_plan {
        Ok(QueryResult::Select {
            columns: plan.columns,
            rows: returned_rows,
        })
    } else {
        Ok(QueryResult::Command {
            tag: "INSERT".to_string(),
            affected,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn view_update_rows(
    cat: &mut Catalog,
    view: &crate::catalog::ViewDef,
    alias: &Option<String>,
    assignments: &[(String, Expr)],
    from: &Option<TableRef>,
    where_clause: &Option<Expr>,
    order_by: &[OrderBy],
    limit: &Option<Expr>,
    offset: &Option<Expr>,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
    returning: &[SelectItem],
) -> Result<QueryResult> {
    cat.ensure_writable(&view.name)?;
    if from.is_some() {
        return Err(Error::new("UPDATE ... FROM is not supported on views"));
    }
    if !view_has_instead_trigger(cat, &view.name, &TriggerEvent::Update(Vec::new())) {
        return Err(Error::new(format!(
            "cannot modify view '{}' because it is a view",
            view.name
        )));
    }
    let view_columns = view_columns(cat, view, bindings)?;
    let table = view_table(view, view_columns.clone());
    let label = alias.clone().unwrap_or_else(|| view.name.clone());
    let mut resolved: Vec<(usize, &Expr)> = Vec::with_capacity(assignments.len());
    for (col, expr) in assignments {
        let ci = view_columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(col))
            .ok_or_else(|| Error::new(format!("no such column: {col}")))?;
        if resolved.iter().any(|(existing, _)| *existing == ci) {
            return Err(Error::new(format!("duplicate assignment: {col}")));
        }
        resolved.push((ci, expr));
    }
    let binding = validate::table_scope(&table, &label);
    if let Some(expr) = where_clause {
        validate::expression(expr, &binding, false, bindings)?;
    }
    for order in order_by {
        validate::expression(&order.expr, &binding, false, bindings)?;
    }
    for (_, expr) in &resolved {
        validate::expression(expr, &binding, false, bindings)?;
    }
    let (offset, limit) = limit_offset(limit, offset, bindings)?;
    let rows = crate::query::view_rows(cat, &view.name, bindings, query_limits)?;
    let names = column_names(&label, &view_columns);
    let mut matched = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        bindings.step(1)?;
        let scope = scope_from_row(&names, row);
        let keep = match where_clause {
            Some(expr) => sql_truthy(&eval_expr_bound(expr, &scope, None, bindings)?)?,
            None => true,
        };
        if !keep {
            continue;
        }
        let mut keys = Vec::with_capacity(order_by.len());
        for order in order_by {
            let value = eval_expr_bound(&order.expr, &scope, None, bindings)?;
            keys.push(crate::eval::expression_collation(&order.expr, &scope).normalize(value));
        }
        matched.push((ri, keys));
    }
    let chosen = ordered_matches(matched, order_by, offset, limit);
    let returning_plan = if returning.is_empty() {
        None
    } else {
        Some(crate::returning::ReturningPlan::compile(
            &table, returning, bindings,
        )?)
    };
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    let mut affected = 0usize;
    for ri in chosen {
        bindings.step(1)?;
        let old_row = &rows[ri];
        let scope = scope_from_row(&names, old_row);
        let mut new_row = old_row.clone();
        for (ci, expr) in &resolved {
            new_row[*ci] = eval_expr_bound(expr, &scope, None, bindings)?;
        }
        let changed: Vec<String> = resolved
            .iter()
            .filter(|(ci, _)| old_row[*ci] != new_row[*ci])
            .map(|(ci, _)| view_columns[*ci].name.clone())
            .collect();
        let triggers = matching_view_triggers(
            cat,
            &view.name,
            TriggerEvent::Update(Vec::new()),
            Some(&changed),
        );
        fire_triggers(
            cat,
            &triggers,
            &view_columns,
            Some(old_row),
            Some(&new_row),
            bindings,
            query_limits,
            depth,
        )?;
        if let Some(plan) = &returning_plan {
            plan.evaluate(
                &table,
                &new_row,
                bindings,
                &mut returned_rows,
                &mut output_bytes,
            )?;
        }
        affected += 1;
    }
    if let Some(plan) = returning_plan {
        Ok(QueryResult::Select {
            columns: plan.columns,
            rows: returned_rows,
        })
    } else {
        Ok(QueryResult::Command {
            tag: "UPDATE".to_string(),
            affected,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn view_delete_rows(
    cat: &mut Catalog,
    view: &crate::catalog::ViewDef,
    where_clause: &Option<Expr>,
    order_by: &[OrderBy],
    limit: &Option<Expr>,
    offset: &Option<Expr>,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
    returning: &[SelectItem],
) -> Result<QueryResult> {
    cat.ensure_writable(&view.name)?;
    if !view_has_instead_trigger(cat, &view.name, &TriggerEvent::Delete) {
        return Err(Error::new(format!(
            "cannot modify view '{}' because it is a view",
            view.name
        )));
    }
    let view_columns = view_columns(cat, view, bindings)?;
    let table = view_table(view, view_columns.clone());
    let binding = validate::table_scope(&table, &view.name);
    if let Some(expr) = where_clause {
        validate::expression(expr, &binding, false, bindings)?;
    }
    for order in order_by {
        validate::expression(&order.expr, &binding, false, bindings)?;
    }
    let (offset, limit) = limit_offset(limit, offset, bindings)?;
    let rows = crate::query::view_rows(cat, &view.name, bindings, query_limits)?;
    let names = column_names(&view.name, &view_columns);
    let mut matched = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        bindings.step(1)?;
        let scope = scope_from_row(&names, row);
        let keep = match where_clause {
            Some(expr) => sql_truthy(&eval_expr_bound(expr, &scope, None, bindings)?)?,
            None => true,
        };
        if !keep {
            continue;
        }
        let mut keys = Vec::with_capacity(order_by.len());
        for order in order_by {
            let value = eval_expr_bound(&order.expr, &scope, None, bindings)?;
            keys.push(crate::eval::expression_collation(&order.expr, &scope).normalize(value));
        }
        matched.push((ri, keys));
    }
    let chosen = ordered_matches(matched, order_by, offset, limit);
    let returning_plan = if returning.is_empty() {
        None
    } else {
        Some(crate::returning::ReturningPlan::compile(
            &table, returning, bindings,
        )?)
    };
    let triggers = matching_view_triggers(cat, &view.name, TriggerEvent::Delete, None);
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    let mut affected = 0usize;
    for ri in chosen {
        bindings.step(1)?;
        let old_row = &rows[ri];
        fire_triggers(
            cat,
            &triggers,
            &view_columns,
            Some(old_row),
            None,
            bindings,
            query_limits,
            depth,
        )?;
        if let Some(plan) = &returning_plan {
            plan.evaluate(
                &table,
                old_row,
                bindings,
                &mut returned_rows,
                &mut output_bytes,
            )?;
        }
        affected += 1;
    }
    if let Some(plan) = returning_plan {
        Ok(QueryResult::Select {
            columns: plan.columns,
            rows: returned_rows,
        })
    } else {
        Ok(QueryResult::Command {
            tag: "DELETE".to_string(),
            affected,
        })
    }
}

fn clear_autoincrement(cat: &mut Catalog, table: &str) {
    let key = table.to_ascii_lowercase();
    if let Some((schema, name)) = key.split_once('.') {
        if let Some(attached) = cat.attached.get_mut(schema) {
            attached.autoincrement.remove(name);
        }
    } else {
        cat.autoincrement.remove(&key);
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_rows(
    cat: &mut Catalog,
    table: &str,
    columns: &[String],
    value_rows: &[Vec<Expr>],
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
    or_conflict: Option<ConflictAlgorithm>,
    on_conflict: Option<&OnConflict>,
    returning: &[SelectItem],
) -> Result<QueryResult> {
    cat.ensure_writable(table)?;
    let algorithm = or_conflict.unwrap_or(ConflictAlgorithm::Abort);
    let auto_col = cat
        .get_table(table)?
        .columns
        .iter()
        .position(|c| c.autoincrement);
    let auto_before = cat.get_autoincrement(table);
    let mut auto_base = auto_before.unwrap_or(0);
    if let Some(ci) = auto_col {
        auto_base = auto_base.max(cat.get_table(table)?.resident_auto_max(ci));
    }
    let (col_indices, table_columns, defaults, data_types, keys, upsert) = {
        let t = cat.get_table(table)?;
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
        let keys = crate::conflict::unique_keys(cat, t)?;
        let upsert = match on_conflict {
            Some(clause) => Some(crate::conflict::resolve_upsert(t, &keys, clause, bindings)?),
            None => None,
        };
        let defaults: Vec<Value> = t
            .columns
            .iter()
            .map(|c| c.default.clone().unwrap_or(Value::Null))
            .collect();
        let data_types: Vec<crate::value::DataType> =
            t.columns.iter().map(|c| c.data_type).collect();
        (
            col_indices,
            t.columns.clone(),
            defaults,
            data_types,
            keys,
            upsert,
        )
    };
    let returning_plan = if returning.is_empty() {
        None
    } else {
        let t = cat.get_table(table)?;
        Some(crate::returning::ReturningPlan::compile(
            t, returning, bindings,
        )?)
    };
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;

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
        let mut full: Row = defaults.clone();
        for (expr, &ci) in exprs.iter().zip(col_indices.iter()) {
            validate::expression(expr, &empty, false, bindings)?;
            let v = eval_expr_bound(expr, &empty, None, bindings)?;
            full[ci] = v.coerce_to(data_types[ci])?;
        }
        new_rows.push(full);
    }

    let table_before = cat.get_table(table)?.clone();
    let mut affected = 0usize;
    let mut result: Result<()> = Ok(());
    for mut row in new_rows {
        let outcome = (|| -> Result<Option<Row>> {
            if let Some(ci) = auto_col {
                if row[ci].is_null() {
                    let next = auto_base
                        .checked_add(1)
                        .ok_or_else(|| Error::new("AUTOINCREMENT counter exhausted"))?;
                    row[ci] = Value::Integer(next);
                }
            }
            if algorithm == ConflictAlgorithm::Replace {
                crate::conflict::apply_replace_defaults(&table_columns, &mut row);
            }
            let check = {
                let table_ref = cat.get_table(table)?;
                crate::conflict::check_row(cat, table_ref, &row, bindings)
            };
            if let Err(error) = check {
                return match algorithm {
                    ConflictAlgorithm::Ignore => Ok(None),
                    ConflictAlgorithm::Fail | ConflictAlgorithm::Rollback => {
                        Err(crate::conflict::mark_error(algorithm, bindings, error))
                    }
                    ConflictAlgorithm::Abort | ConflictAlgorithm::Replace => Err(error),
                };
            }
            let mut matches: Vec<(usize, usize)> = Vec::new();
            if !keys.is_empty() {
                let table_ref = cat.get_table(table)?;
                let rows = &table_ref.rows;
                for (position, existing) in rows.iter().enumerate() {
                    bindings.step(1)?;
                    for (index, key) in keys.iter().enumerate() {
                        if crate::conflict::matches(table_ref, key, &row, existing)? {
                            matches.push((index, position));
                        }
                    }
                }
            }
            if matches.is_empty() {
                let before = matching_triggers(
                    cat,
                    table,
                    TriggerTiming::Before,
                    TriggerEvent::Insert,
                    None,
                );
                fire_triggers(
                    cat,
                    &before,
                    &table_columns,
                    None,
                    Some(&row),
                    bindings,
                    query_limits,
                    depth,
                )?;
                cat.get_table_mut(table)?.append_rows(vec![row.clone()])?;
                let after =
                    matching_triggers(cat, table, TriggerTiming::After, TriggerEvent::Insert, None);
                fire_triggers(
                    cat,
                    &after,
                    &table_columns,
                    None,
                    Some(&row),
                    bindings,
                    query_limits,
                    depth,
                )?;
                if let Some(ci) = auto_col {
                    if let Some(Value::Integer(value)) = row.get(ci) {
                        auto_base = auto_base.max(*value);
                    }
                }
                if let Some(plan) = &returning_plan {
                    let table_ref = cat.get_table(table)?;
                    plan.evaluate(
                        table_ref,
                        &row,
                        bindings,
                        &mut returned_rows,
                        &mut output_bytes,
                    )?;
                }
                return Ok(Some(row));
            }
            if let Some(plan) = &upsert {
                let target_match = plan
                    .target
                    .map(|target| matches.iter().any(|(key, _)| *key == target))
                    .unwrap_or(!matches.is_empty());
                if target_match {
                    if !plan.update {
                        return Ok(None);
                    }
                    let target = plan.target.ok_or_else(|| {
                        Error::new("ON CONFLICT DO UPDATE requires a conflict target")
                    })?;
                    let (_, position) = matches
                        .iter()
                        .find(|(key, _)| *key == target)
                        .copied()
                        .expect("target conflict exists");
                    let existing = cat.get_table(table)?.rows[position].clone();
                    let take = match plan.where_clause {
                        Some(expr) => {
                            let table_ref = cat.get_table(table)?;
                            let scope = crate::conflict::upsert_scope(table_ref, &existing, &row);
                            sql_truthy(&eval_expr_bound(expr, &scope, None, bindings)?)?
                        }
                        None => true,
                    };
                    if !take {
                        return Ok(None);
                    }
                    let updated = {
                        let table_ref = cat.get_table(table)?;
                        crate::conflict::update_row(
                            table_ref,
                            &existing,
                            &row,
                            &plan.assignments,
                            bindings,
                        )?
                    };
                    let check = {
                        let table_ref = cat.get_table(table)?;
                        crate::conflict::check_row(cat, table_ref, &updated, bindings)
                    };
                    if let Err(error) = check {
                        return match algorithm {
                            ConflictAlgorithm::Ignore => Ok(None),
                            ConflictAlgorithm::Fail | ConflictAlgorithm::Rollback => {
                                Err(crate::conflict::mark_error(algorithm, bindings, error))
                            }
                            ConflictAlgorithm::Abort | ConflictAlgorithm::Replace => Err(error),
                        };
                    }
                    let mut duplicate = None;
                    {
                        let table_ref = cat.get_table(table)?;
                        let rows = &table_ref.rows;
                        for (other_position, other) in rows.iter().enumerate() {
                            if other_position == position {
                                continue;
                            }
                            bindings.step(1)?;
                            for key in &keys {
                                if crate::conflict::matches(table_ref, key, &updated, other)? {
                                    duplicate = Some(crate::conflict::unique_error(key));
                                    break;
                                }
                            }
                            if duplicate.is_some() {
                                break;
                            }
                        }
                    }
                    if let Some(error) = duplicate {
                        return match algorithm {
                            ConflictAlgorithm::Ignore => Ok(None),
                            ConflictAlgorithm::Fail | ConflictAlgorithm::Rollback => {
                                Err(crate::conflict::mark_error(algorithm, bindings, error))
                            }
                            ConflictAlgorithm::Abort | ConflictAlgorithm::Replace => Err(error),
                        };
                    }
                    let changed: Vec<String> = table_columns
                        .iter()
                        .zip(existing.iter().zip(updated.iter()))
                        .filter(|(_, (old, new))| old != new)
                        .map(|(column, _)| column.name.clone())
                        .collect();
                    let before = matching_triggers(
                        cat,
                        table,
                        TriggerTiming::Before,
                        TriggerEvent::Update(Vec::new()),
                        Some(&changed),
                    );
                    fire_triggers(
                        cat,
                        &before,
                        &table_columns,
                        Some(&existing),
                        Some(&updated),
                        bindings,
                        query_limits,
                        depth,
                    )?;
                    cat.get_table_mut(table)?
                        .apply_updates(vec![(position, updated.clone())])?;
                    let after = matching_triggers(
                        cat,
                        table,
                        TriggerTiming::After,
                        TriggerEvent::Update(Vec::new()),
                        Some(&changed),
                    );
                    fire_triggers(
                        cat,
                        &after,
                        &table_columns,
                        Some(&existing),
                        Some(&updated),
                        bindings,
                        query_limits,
                        depth,
                    )?;
                    if let Some(ci) = auto_col {
                        if let Some(Value::Integer(value)) = updated.get(ci) {
                            auto_base = auto_base.max(*value);
                        }
                    }
                    if let Some(plan) = &returning_plan {
                        let table_ref = cat.get_table(table)?;
                        plan.evaluate(
                            table_ref,
                            &updated,
                            bindings,
                            &mut returned_rows,
                            &mut output_bytes,
                        )?;
                    }
                    return Ok(Some(updated));
                }
            }
            match algorithm {
                ConflictAlgorithm::Ignore => Ok(None),
                ConflictAlgorithm::Replace => {
                    let removed: HashSet<usize> =
                        matches.iter().map(|(_, position)| *position).collect();
                    let before = matching_triggers(
                        cat,
                        table,
                        TriggerTiming::Before,
                        TriggerEvent::Insert,
                        None,
                    );
                    fire_triggers(
                        cat,
                        &before,
                        &table_columns,
                        None,
                        Some(&row),
                        bindings,
                        query_limits,
                        depth,
                    )?;
                    let target = cat.get_table_mut(table)?;
                    target.remove_rows(&removed)?;
                    target.append_rows(vec![row.clone()])?;
                    let after = matching_triggers(
                        cat,
                        table,
                        TriggerTiming::After,
                        TriggerEvent::Insert,
                        None,
                    );
                    fire_triggers(
                        cat,
                        &after,
                        &table_columns,
                        None,
                        Some(&row),
                        bindings,
                        query_limits,
                        depth,
                    )?;
                    if let Some(ci) = auto_col {
                        if let Some(Value::Integer(value)) = row.get(ci) {
                            auto_base = auto_base.max(*value);
                        }
                    }
                    if let Some(plan) = &returning_plan {
                        let table_ref = cat.get_table(table)?;
                        plan.evaluate(
                            table_ref,
                            &row,
                            bindings,
                            &mut returned_rows,
                            &mut output_bytes,
                        )?;
                    }
                    Ok(Some(row))
                }
                ConflictAlgorithm::Fail
                | ConflictAlgorithm::Rollback
                | ConflictAlgorithm::Abort => {
                    let error = crate::conflict::unique_error(&keys[matches[0].0]);
                    Err(crate::conflict::mark_error(algorithm, bindings, error))
                }
            }
        })();
        match outcome {
            Ok(Some(_)) => {
                if let Some(ci) = auto_col.filter(|_| !cat.triggers.is_empty()) {
                    // Preserve inserts performed by an AFTER trigger before
                    // generating the next candidate or storing our counter.
                    auto_base = auto_base
                        .max(cat.get_autoincrement(table).unwrap_or(0))
                        .max(cat.get_table(table)?.resident_auto_max(ci));
                }
                affected += 1;
            }
            Ok(None) => {}
            Err(error) => {
                result = Err(error);
                break;
            }
        }
    }
    if let Err(error) = result {
        if bindings.partial_statement() && !bindings.rollback_transaction() {
            if auto_col.is_some() {
                cat.set_autoincrement(table, auto_base);
            }
            return Err(error);
        }
        *cat.get_table_mut(table)? = table_before;
        if auto_col.is_some() {
            match auto_before {
                Some(value) => cat.set_autoincrement(table, value),
                None => clear_autoincrement(cat, table),
            }
        }
        return Err(error);
    }
    if auto_col.is_some() {
        cat.set_autoincrement(table, auto_base);
    }
    if let Some(plan) = returning_plan {
        Ok(QueryResult::Select {
            columns: plan.columns,
            rows: returned_rows,
        })
    } else {
        Ok(QueryResult::Command {
            tag: "INSERT".to_string(),
            affected,
        })
    }
}

fn limit_offset(
    limit: &Option<Expr>,
    offset: &Option<Expr>,
    bindings: &Bindings<'_>,
) -> Result<(usize, usize)> {
    for expr in limit.iter().chain(offset.iter()) {
        crate::query::validate_constant(expr, bindings)?;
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
    Ok((offset, limit))
}

/// Order matched row positions by evaluated keys and keep the LIMIT/OFFSET slice.
fn ordered_matches(
    mut matched: Vec<(usize, Vec<Value>)>,
    order_by: &[OrderBy],
    offset: usize,
    limit: usize,
) -> Vec<usize> {
    if !order_by.is_empty() {
        matched.sort_by(|a, b| {
            for (i, order) in order_by.iter().enumerate() {
                let cmp = a.1[i].cmp(&b.1[i]);
                if cmp != Ordering::Equal {
                    return if order.desc { cmp.reverse() } else { cmp };
                }
            }
            Ordering::Equal
        });
    }
    matched
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(ri, _)| ri)
        .collect()
}

type UpdatePlan<'a> = (
    Vec<(usize, &'a Expr)>,
    String,
    Vec<ColumnName>,
    Vec<ColumnDef>,
    Vec<crate::value::DataType>,
    Vec<(usize, Row, Row)>,
);

#[allow(clippy::too_many_arguments)]
fn update_rows(
    cat: &mut Catalog,
    table: &str,
    alias: &Option<String>,
    assignments: &[(String, Expr)],
    from: &Option<TableRef>,
    where_clause: &Option<Expr>,
    order_by: &[OrderBy],
    limit: &Option<Expr>,
    offset: &Option<Expr>,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
    returning: &[SelectItem],
) -> Result<QueryResult> {
    cat.ensure_writable(table)?;
    let (resolved, label, names, table_columns, data_types, updates): UpdatePlan<'_> = {
        let t = cat.get_table(table)?;
        let label = alias.clone().unwrap_or_else(|| t.name.clone());
        let (offset, limit) = limit_offset(limit, offset, bindings)?;
        let mut resolved: Vec<(usize, &Expr)> = Vec::with_capacity(assignments.len());
        let mut assigned = HashSet::new();
        for (col, expr) in assignments {
            let ci = t
                .column_index(col)
                .ok_or_else(|| Error::new(format!("no such column: {col}")))?;
            if !assigned.insert(ci) {
                return Err(Error::new(format!("duplicate assignment: {col}")));
            }
            resolved.push((ci, expr));
        }
        let names = column_names(&label, &t.columns);
        let updates = if let Some(from) = from {
            let base_label = crate::query::table_label(&from.name, &from.alias);
            if base_label.eq_ignore_ascii_case(&label) {
                return Err(Error::new(format!(
                    "duplicate table alias in UPDATE FROM: {base_label}"
                )));
            }
            let mut seen_labels = vec![label.to_ascii_lowercase(), base_label.to_ascii_lowercase()];
            for join in &from.joins {
                let join_label = crate::query::table_label(&join.table, &join.alias);
                if seen_labels
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&join_label))
                {
                    return Err(Error::new(format!(
                        "duplicate table alias in UPDATE FROM: {join_label}"
                    )));
                }
                seen_labels.push(join_label.to_ascii_lowercase());
            }
            let source = validate::source_scope(cat, &Some(from.clone()), bindings)?;
            let mut validation = validate::table_scope(t, &label);
            validation.entries.extend(source.entries);
            if let Some(expr) = where_clause {
                validate::expression(expr, &validation, false, bindings)?;
            }
            for order in order_by {
                validate::expression(&order.expr, &validation, false, bindings)?;
            }
            for (_, expr) in &resolved {
                validate::expression(expr, &validation, false, bindings)?;
            }
            let disk = bindings
                .disk_context()
                .map(|context| context.temp_update_source(from, bindings))
                .transpose()?;
            let scopes = if disk.is_none() {
                let mut budget = QueryBudget::new(query_limits);
                build_source(cat, &Some(from.clone()), None, bindings, &mut budget)?.0
            } else {
                Vec::new()
            };
            let mut matched: Vec<(usize, Vec<Value>, Row)> = Vec::new();
            for ri in 0..t.rows.len() {
                bindings.step(1)?;
                let old = &t.rows[ri];
                let target_scope = scope_from_row(&names, old);
                let candidate = |source: &Scope| -> Result<Option<Scope>> {
                    let mut combined = target_scope.clone();
                    combined.entries.extend(source.entries.iter().cloned());
                    let keep = match where_clause {
                        Some(expr) => {
                            sql_truthy(&eval_expr_bound(expr, &combined, None, bindings)?)?
                        }
                        None => true,
                    };
                    Ok(keep.then_some(combined))
                };
                let chosen = if let Some(disk) = &disk {
                    disk.scopes()?
                        .find_map(|source| source.and_then(|scope| candidate(&scope)).transpose())
                        .transpose()?
                } else {
                    scopes
                        .iter()
                        .find_map(|source| candidate(source).transpose())
                        .transpose()?
                };
                let Some(scope) = chosen else {
                    continue;
                };
                let mut new_row = old.clone();
                for (ci, expr) in &resolved {
                    let value = eval_expr_bound(expr, &scope, None, bindings)?;
                    new_row[*ci] = value.coerce_to(t.columns[*ci].data_type)?;
                }
                let mut keys = Vec::with_capacity(order_by.len());
                for order in order_by {
                    let value = eval_expr_bound(&order.expr, &scope, None, bindings)?;
                    keys.push(
                        crate::eval::expression_collation(&order.expr, &scope).normalize(value),
                    );
                }
                matched.push((ri, keys, new_row));
            }
            if !order_by.is_empty() {
                matched.sort_by(|a, b| {
                    for (index, order) in order_by.iter().enumerate() {
                        let cmp = a.1[index].cmp(&b.1[index]);
                        if cmp != Ordering::Equal {
                            return if order.desc { cmp.reverse() } else { cmp };
                        }
                    }
                    Ordering::Equal
                });
            }
            matched
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|(ri, _, new_row)| (ri, t.rows[ri].clone(), new_row))
                .collect()
        } else {
            let binding = validate::table_scope(t, &label);
            if let Some(expr) = where_clause {
                validate::expression(expr, &binding, false, bindings)?;
            }
            for order in order_by {
                validate::expression(&order.expr, &binding, false, bindings)?;
            }
            for (_, expr) in &resolved {
                validate::expression(expr, &binding, false, bindings)?;
            }
            let positions: Vec<usize> = match lookup_index(cat, t, &label, where_clause, bindings) {
                Some(p) => p.into_iter().filter(|&i| i < t.rows.len()).collect(),
                None => (0..t.rows.len()).collect(),
            };
            let mut matched = Vec::new();
            for ri in positions {
                bindings.step(1)?;
                let row = &t.rows[ri];
                let scope = scope_from_row(&names, row);
                let keep = match where_clause {
                    Some(e) => sql_truthy(&eval_expr_bound(e, &scope, None, bindings)?)?,
                    None => true,
                };
                if !keep {
                    continue;
                }
                let mut keys = Vec::with_capacity(order_by.len());
                for order in order_by {
                    let value = eval_expr_bound(&order.expr, &scope, None, bindings)?;
                    keys.push(
                        crate::eval::expression_collation(&order.expr, &scope).normalize(value),
                    );
                }
                matched.push((ri, keys));
            }
            let chosen = ordered_matches(matched, order_by, offset, limit);
            let mut updates = Vec::with_capacity(chosen.len());
            for ri in chosen {
                let row = &t.rows[ri];
                let scope = scope_from_row(&names, row);
                let mut new_row = row.clone();
                for (ci, expr) in &resolved {
                    let v = eval_expr_bound(expr, &scope, None, bindings)?;
                    new_row[*ci] = v.coerce_to(t.columns[*ci].data_type)?;
                }
                updates.push((ri, row.clone(), new_row));
            }
            updates
        };
        let table_columns = t.columns.clone();
        let data_types = t.columns.iter().map(|c| c.data_type).collect();
        (resolved, label, names, table_columns, data_types, updates)
    };
    let _ = (label, names, data_types);
    let returning_plan = if returning.is_empty() {
        None
    } else {
        let t = cat.get_table(table)?;
        Some(crate::returning::ReturningPlan::compile(
            t, returning, bindings,
        )?)
    };
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    let mut after_rows = Vec::with_capacity(updates.len());
    for (_, old_row, new_row) in &updates {
        let changed: Vec<String> = resolved
            .iter()
            .filter(|(ci, _)| old_row[*ci] != new_row[*ci])
            .map(|(ci, _)| table_columns[*ci].name.clone())
            .collect();
        let before = matching_triggers(
            cat,
            table,
            TriggerTiming::Before,
            TriggerEvent::Update(Vec::new()),
            Some(&changed),
        );
        fire_triggers(
            cat,
            &before,
            &table_columns,
            Some(old_row),
            Some(new_row),
            bindings,
            query_limits,
            depth,
        )?;
        if let Some(plan) = &returning_plan {
            let table_ref = cat.get_table(table)?;
            plan.evaluate(
                table_ref,
                new_row,
                bindings,
                &mut returned_rows,
                &mut output_bytes,
            )?;
        }
        after_rows.push((old_row.clone(), new_row.clone(), changed));
    }
    let affected = updates.len();
    cat.get_table_mut(table)?
        .apply_updates(updates.into_iter().map(|(ri, _, new)| (ri, new)).collect())?;
    for (old_row, new_row, changed) in &after_rows {
        let after = matching_triggers(
            cat,
            table,
            TriggerTiming::After,
            TriggerEvent::Update(Vec::new()),
            Some(changed),
        );
        fire_triggers(
            cat,
            &after,
            &table_columns,
            Some(old_row),
            Some(new_row),
            bindings,
            query_limits,
            depth,
        )?;
    }
    if let Some(plan) = returning_plan {
        Ok(QueryResult::Select {
            columns: plan.columns,
            rows: returned_rows,
        })
    } else {
        Ok(QueryResult::Command {
            tag: "UPDATE".to_string(),
            affected,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn delete_rows(
    cat: &mut Catalog,
    table: &str,
    where_clause: &Option<Expr>,
    order_by: &[OrderBy],
    limit: &Option<Expr>,
    offset: &Option<Expr>,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
    depth: usize,
    returning: &[SelectItem],
) -> Result<QueryResult> {
    cat.ensure_writable(table)?;
    let (removed, old_rows, table_columns): (HashSet<usize>, Vec<Row>, Vec<ColumnDef>) = {
        let t = cat.get_table(table)?;
        let binding = validate::table_scope(t, &t.name);
        if let Some(expr) = &where_clause {
            validate::expression(expr, &binding, false, bindings)?;
        }
        for order in order_by {
            validate::expression(&order.expr, &binding, false, bindings)?;
        }
        let (offset, limit) = limit_offset(limit, offset, bindings)?;
        let names = column_names(&t.name, &t.columns);
        let positions = lookup_index(cat, t, &t.name, where_clause, bindings)
            .unwrap_or_else(|| (0..t.rows.len()).collect());
        let mut matched = Vec::new();
        for ri in positions {
            bindings.step(1)?;
            let scope = scope_from_row(&names, &t.rows[ri]);
            let keep = match &where_clause {
                Some(expr) => sql_truthy(&eval_expr_bound(expr, &scope, None, bindings)?)?,
                None => true,
            };
            if !keep {
                continue;
            }
            let mut keys = Vec::with_capacity(order_by.len());
            for order in order_by {
                let value = eval_expr_bound(&order.expr, &scope, None, bindings)?;
                keys.push(crate::eval::expression_collation(&order.expr, &scope).normalize(value));
            }
            matched.push((ri, keys));
        }
        let removed: HashSet<usize> = ordered_matches(matched, order_by, offset, limit)
            .into_iter()
            .collect();
        let mut indices: Vec<usize> = removed.iter().copied().collect();
        indices.sort_unstable();
        let old_rows: Vec<Row> = indices.iter().map(|ri| t.rows[*ri].clone()).collect();
        (removed, old_rows, t.columns.clone())
    };
    let affected = removed.len();
    let returning_plan = if returning.is_empty() {
        None
    } else {
        let t = cat.get_table(table)?;
        Some(crate::returning::ReturningPlan::compile(
            t, returning, bindings,
        )?)
    };
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    if let Some(plan) = &returning_plan {
        let table_ref = cat.get_table(table)?;
        for row in &old_rows {
            plan.evaluate(
                table_ref,
                row,
                bindings,
                &mut returned_rows,
                &mut output_bytes,
            )?;
        }
    }
    let before = matching_triggers(
        cat,
        table,
        TriggerTiming::Before,
        TriggerEvent::Delete,
        None,
    );
    for row in &old_rows {
        fire_triggers(
            cat,
            &before,
            &table_columns,
            Some(row),
            None,
            bindings,
            query_limits,
            depth,
        )?;
    }
    cat.get_table_mut(table)?.remove_rows(&removed)?;
    let after = matching_triggers(cat, table, TriggerTiming::After, TriggerEvent::Delete, None);
    for row in &old_rows {
        fire_triggers(
            cat,
            &after,
            &table_columns,
            Some(row),
            None,
            bindings,
            query_limits,
            depth,
        )?;
    }
    if let Some(plan) = returning_plan {
        Ok(QueryResult::Select {
            columns: plan.columns,
            rows: returned_rows,
        })
    } else {
        Ok(QueryResult::Command {
            tag: "DELETE".to_string(),
            affected,
        })
    }
}

pub(crate) fn values_schema(rows: &[Vec<Expr>], bindings: &Bindings<'_>) -> Result<Vec<String>> {
    let empty = Scope::default();
    let first = rows
        .first()
        .ok_or_else(|| Error::new("VALUES needs at least one row"))?;
    if first.is_empty() {
        return Err(Error::new("VALUES row needs at least one column"));
    }
    for row in rows {
        if row.len() != first.len() {
            return Err(Error::new(
                "all VALUES rows must have the same number of columns",
            ));
        }
        for expr in row {
            validate::expression(expr, &empty, false, bindings)?;
        }
    }
    Ok((1..=first.len()).map(|i| format!("column{i}")).collect())
}

pub(crate) fn values_rows(
    rows: &[Vec<Expr>],
    order_by: &[OrderBy],
    limit: &Option<Expr>,
    offset: &Option<Expr>,
    bindings: &Bindings<'_>,
) -> Result<QueryResult> {
    let columns = values_schema(rows, bindings)?;
    let names: Vec<ColumnName> = columns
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
        validate::expression(&order.expr, &scope, false, bindings)?;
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
        resolved.push(OrderBy {
            expr,
            desc: order.desc,
        });
    }
    let (offset, limit) = limit_offset(limit, offset, bindings)?;
    let empty = Scope::default();
    let mut evaluated: Vec<(Vec<Value>, Row)> = Vec::with_capacity(rows.len());
    for row in rows {
        bindings.step(1)?;
        let mut values = Vec::with_capacity(row.len());
        for expr in row {
            values.push(eval_expr_bound(expr, &empty, None, bindings)?);
        }
        let row_scope = scope_from_row(&names, &values);
        let mut keys = Vec::with_capacity(resolved.len());
        for order in &resolved {
            let value = eval_expr_bound(&order.expr, &row_scope, None, bindings)?;
            keys.push(crate::eval::expression_collation(&order.expr, &row_scope).normalize(value));
        }
        evaluated.push((keys, values));
    }
    if !resolved.is_empty() {
        evaluated.sort_by(|a, b| {
            for (i, order) in resolved.iter().enumerate() {
                let cmp = a.0[i].cmp(&b.0[i]);
                if cmp != Ordering::Equal {
                    return if order.desc { cmp.reverse() } else { cmp };
                }
            }
            Ordering::Equal
        });
    }
    let rows = evaluated
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, values)| values)
        .collect();
    Ok(QueryResult::Select { columns, rows })
}

// ----- SELECT -----

/// One joined row per entry plus the (table, column, collation) layout of FROM.
pub(crate) type ColumnName = (Rc<str>, Rc<str>, Collation);
type Source = (Vec<Scope>, Vec<(String, String, Collation)>);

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

fn hidden_source_columns(
    cat: &Catalog,
    from: &Option<crate::ast::TableRef>,
    bindings: &Bindings<'_>,
) -> Result<std::collections::BTreeSet<(String, String)>> {
    let mut hidden = std::collections::BTreeSet::new();
    let Some(from) = from else {
        return Ok(hidden);
    };
    let mut collect = |name: &str, args: Option<&[Expr]>, alias: &Option<String>| -> Result<()> {
        let table = crate::query::source_table(cat, bindings, name, args)?;
        if table.columns.iter().any(|column| column.hidden) {
            let label = crate::query::table_label(name, alias).to_ascii_lowercase();
            for column in &table.columns {
                if column.hidden {
                    hidden.insert((label.clone(), column.name.to_ascii_lowercase()));
                }
            }
        }
        Ok(())
    };
    collect(&from.name, from.arguments.as_deref(), &from.alias)?;
    for join in &from.joins {
        collect(
            &join.table,
            join.arguments.as_deref(),
            &join.alias,
        )?;
    }
    Ok(hidden)
}

pub(crate) struct SelectPlan<'a> {
    pub(crate) projections: Vec<Proj<'a>>,
    pub(crate) names: Vec<String>,
    pub(crate) aggregated: bool,
    pub(crate) group_by: Vec<Expr>,
    pub(crate) having: Option<Expr>,
    pub(crate) order_by: Vec<OrderBy>,
    layout: Vec<(String, String, Collation)>,
}

impl SelectPlan<'_> {
    /// Replace window calls in projections and ORDER BY expressions with
    /// lookup columns. Window calls are appended to `windows` in slot order:
    /// projection slots first, then ORDER BY slots. Returns the rewritten
    /// ORDER BY expressions (one per input order term).
    pub(crate) fn rewrite_windows(
        &mut self,
        order_by: &[OrderBy],
        windows: &mut Vec<WindowExpr>,
    ) -> Vec<Expr> {
        let projections = std::mem::take(&mut self.projections);
        self.projections = projections
            .into_iter()
            .map(|projection| Proj {
                expr: Cow::Owned(crate::eval::extract_windows(
                    projection.expr.as_ref(),
                    windows,
                )),
                name: projection.name,
            })
            .collect();
        order_by
            .iter()
            .map(|order| crate::eval::extract_windows(&order.expr, windows))
            .collect()
    }
}

pub(crate) fn plan_select<'a>(
    cat: &Catalog,
    sel: &'a Select,
    bindings: &Bindings<'_>,
) -> Result<SelectPlan<'a>> {
    let binding = validate::source_scope(cat, &sel.from, bindings)?;
    let hidden = hidden_source_columns(cat, &sel.from, bindings)?;
    let layout: Vec<_> = binding
        .entries
        .iter()
        .filter(|(table, column, _, _)| {
            !hidden.contains(&(table.to_ascii_lowercase(), column.to_ascii_lowercase()))
        })
        .map(|(t, c, _, collation)| (t.to_string(), c.to_string(), *collation))
        .collect();
    let projections = plan_projections(&sel.projections, &layout)?;
    let names: Vec<String> = projections.iter().map(|p| p.name.clone()).collect();
    let group_by = plan_group_by(&sel.group_by, &projections, &binding)?;
    let having = plan_having(sel.having.as_ref(), &projections, &binding)?;
    validate::select_clauses(sel, &group_by, having.as_ref(), &binding, bindings)?;
    for group in &group_by {
        if contains_aggregate(group) {
            return Err(Error::new(
                "aggregate functions are not allowed in GROUP BY",
            ));
        }
    }
    let mut order_by = Vec::with_capacity(sel.order_by.len());
    for order in &sel.order_by {
        order_by.push(OrderBy {
            expr: plan_order_expr(&order.expr, &projections, &binding)?,
            desc: order.desc,
        });
    }
    let aggregated = !group_by.is_empty()
        || projections.iter().any(|p| contains_aggregate(&p.expr))
        || having.as_ref().is_some_and(contains_aggregate)
        || order_by.iter().any(|o| contains_aggregate(&o.expr));
    if having.is_some() && !aggregated {
        return Err(Error::new("HAVING requires GROUP BY or an aggregate"));
    }
    let has_window = projections
        .iter()
        .any(|projection| crate::eval::contains_window(&projection.expr))
        || order_by
            .iter()
            .any(|order| crate::eval::contains_window(&order.expr));
    if has_window && aggregated {
        return Err(Error::new(
            "window functions cannot be combined with GROUP BY or aggregate functions",
        ));
    }
    for p in &projections {
        validate::expression_with_window(&p.expr, &binding, true, true, bindings)?;
        if aggregated {
            validate::grouped(&p.expr, &binding, &group_by, bindings)?;
        }
    }
    if aggregated {
        if let Some(having) = &having {
            validate::grouped(having, &binding, &group_by, bindings)?;
        }
    }
    for ob in &order_by {
        validate::expression_with_window(&ob.expr, &binding, true, true, bindings)?;
        if aggregated {
            validate::grouped(&ob.expr, &binding, &group_by, bindings)?;
        }
        // DISTINCT keeps one representative row per value, so ordering by an
        // expression outside the result set would silently depend on which
        // duplicate arrived first (and therefore on the chosen scan path).
        if sel.distinct
            && !projections
                .iter()
                .any(|p| validate::same_expression(&ob.expr, &p.expr, &binding))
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
        group_by,
        having,
        order_by,
        layout,
    })
}

/// Resolve HAVING references to output aliases anywhere in the expression.
/// A real source column always wins over an alias.
fn plan_having(
    having: Option<&Expr>,
    projections: &[Proj<'_>],
    binding: &Scope,
) -> Result<Option<Expr>> {
    fn resolve(expr: &Expr, projections: &[Proj<'_>], binding: &Scope) -> Result<Expr> {
        let recurse = |e: &Expr| resolve(e, projections, binding);
        Ok(match expr {
            Expr::Column { table: None, name } => {
                let is_source = binding
                    .entries
                    .iter()
                    .any(|(_, column, _, _)| column.eq_ignore_ascii_case(name));
                if is_source {
                    return Ok(expr.clone());
                }
                let mut matches = projections
                    .iter()
                    .filter(|p| p.name.eq_ignore_ascii_case(name));
                match matches.next() {
                    Some(first)
                        if matches.all(|p| {
                            validate::same_expression(p.expr.as_ref(), first.expr.as_ref(), binding)
                        }) =>
                    {
                        first.expr.as_ref().clone()
                    }
                    Some(_) => return Err(Error::new(format!("ambiguous HAVING alias: {name}"))),
                    None => expr.clone(),
                }
            }
            Expr::Unary { op, expr: inner } => Expr::Unary {
                op: *op,
                expr: Box::new(recurse(inner)?),
            },
            Expr::Binary { left, op, right } => Expr::Binary {
                left: Box::new(recurse(left)?),
                op: *op,
                right: Box::new(recurse(right)?),
            },
            Expr::IsNull {
                expr: inner,
                negated,
            } => Expr::IsNull {
                expr: Box::new(recurse(inner)?),
                negated: *negated,
            },
            Expr::Cast { expr: inner, to } => Expr::Cast {
                expr: Box::new(recurse(inner)?),
                to: *to,
            },
            Expr::Collate {
                expr: inner,
                collation,
            } => Expr::Collate {
                expr: Box::new(recurse(inner)?),
                collation: *collation,
            },
            Expr::Between {
                expr: inner,
                low,
                high,
                negated,
            } => Expr::Between {
                expr: Box::new(recurse(inner)?),
                low: Box::new(recurse(low)?),
                high: Box::new(recurse(high)?),
                negated: *negated,
            },
            Expr::InList {
                expr: inner,
                list,
                negated,
            } => Expr::InList {
                expr: Box::new(recurse(inner)?),
                list: list
                    .iter()
                    .map(|item| resolve(item, projections, binding))
                    .collect::<Result<Vec<_>>>()?,
                negated: *negated,
            },
            Expr::Like {
                expr: inner,
                pattern,
                negated,
            } => Expr::Like {
                expr: Box::new(recurse(inner)?),
                pattern: Box::new(recurse(pattern)?),
                negated: *negated,
            },
            Expr::Glob {
                expr: inner,
                pattern,
                negated,
            } => Expr::Glob {
                expr: Box::new(recurse(inner)?),
                pattern: Box::new(recurse(pattern)?),
                negated: *negated,
            },
            Expr::Is {
                left,
                right,
                negated,
            } => Expr::Is {
                left: Box::new(recurse(left)?),
                right: Box::new(recurse(right)?),
                negated: *negated,
            },
            Expr::Function {
                name,
                args,
                distinct,
                filter,
            } => Expr::Function {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|arg| resolve(arg, projections, binding))
                    .collect::<Result<Vec<_>>>()?,
                distinct: *distinct,
                filter: filter
                    .as_ref()
                    .map(|filter| resolve(filter, projections, binding).map(Box::new))
                    .transpose()?,
            },
            Expr::Case {
                operand,
                branches,
                else_expr,
            } => Expr::Case {
                operand: operand
                    .as_ref()
                    .map(|e| resolve(e, projections, binding).map(Box::new))
                    .transpose()?,
                branches: branches
                    .iter()
                    .map(|(when, then)| {
                        Ok((
                            resolve(when, projections, binding)?,
                            resolve(then, projections, binding)?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?,
                else_expr: else_expr
                    .as_ref()
                    .map(|e| resolve(e, projections, binding).map(Box::new))
                    .transpose()?,
            },
            other => other.clone(),
        })
    }
    having
        .map(|expr| resolve(expr, projections, binding))
        .transpose()
}

/// Resolve GROUP BY ordinals and output aliases into projection expressions.
fn plan_group_by(groups: &[Expr], projections: &[Proj<'_>], binding: &Scope) -> Result<Vec<Expr>> {
    let mut out = Vec::with_capacity(groups.len());
    for group in groups {
        if let Expr::Literal(Value::Integer(k)) = group {
            if *k < 1 || *k as usize > projections.len() {
                return Err(Error::new(format!(
                    "GROUP BY term out of range - should be between 1 and {}",
                    projections.len()
                )));
            }
            out.push(projections[*k as usize - 1].expr.as_ref().clone());
            continue;
        }
        if let Expr::Column { table: None, name } = group {
            // A real source column wins over an output alias.
            let is_source = binding
                .entries
                .iter()
                .any(|(_, column, _, _)| column.eq_ignore_ascii_case(name));
            if !is_source {
                let mut matches = projections
                    .iter()
                    .filter(|p| p.name.eq_ignore_ascii_case(name));
                if let Some(first) = matches.next() {
                    if matches.all(|p| {
                        validate::same_expression(p.expr.as_ref(), first.expr.as_ref(), binding)
                    }) {
                        out.push(first.expr.as_ref().clone());
                        continue;
                    }
                    return Err(Error::new(format!("ambiguous GROUP BY alias: {name}")));
                }
            }
        }
        out.push(group.clone());
    }
    Ok(out)
}

/// Resolve one ORDER BY term: a 1-based output ordinal or an output alias.
fn plan_order_expr(expr: &Expr, projections: &[Proj<'_>], binding: &Scope) -> Result<Expr> {
    match expr {
        Expr::Literal(Value::Integer(k)) => {
            if *k < 1 || *k as usize > projections.len() {
                return Err(Error::new(format!(
                    "ORDER BY term out of range - should be between 1 and {}",
                    projections.len()
                )));
            }
            Ok(projections[*k as usize - 1].expr.as_ref().clone())
        }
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
                        validate::same_expression(p.expr.as_ref(), first.expr.as_ref(), binding)
                    }) =>
                {
                    Ok(first.expr.as_ref().clone())
                }
                Some(_) => Err(Error::new(format!("ambiguous ORDER BY alias: {name}"))),
                None => Ok(expr.clone()),
            }
        }
        _ => Ok(expr.clone()),
    }
}

pub(crate) fn run_select(
    cat: &Catalog,
    sel: &Select,
    plan: SelectPlan<'_>,
    bindings: &Bindings<'_>,
    query_limits: QueryLimits,
) -> Result<QueryResult> {
    let SelectPlan {
        mut projections,
        names,
        aggregated,
        group_by,
        having,
        order_by,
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

    // Evaluate window functions once over the filtered rows and append their
    // values as synthetic scope columns. Rewritten projections and ORDER BY
    // terms then read those columns like ordinary fields.
    let has_windows = projections
        .iter()
        .any(|projection| crate::eval::contains_window(&projection.expr))
        || order_by
            .iter()
            .any(|order| crate::eval::contains_window(&order.expr));
    let mut order_exprs = Vec::new();
    if has_windows {
        let mut windows = Vec::new();
        let mut rewritten = SelectPlan {
            projections: std::mem::take(&mut projections),
            names: Vec::new(),
            aggregated,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            layout: layout.clone(),
        };
        order_exprs = rewritten.rewrite_windows(&order_by, &mut windows);
        projections = rewritten.projections;
        let label: Rc<str> = Rc::from("__rusql_window");
        for (slot, window) in windows.iter().enumerate() {
            let mut inputs = Vec::with_capacity(filtered.len());
            for scope in &filtered {
                bindings.step(1)?;
                inputs.push(crate::eval::WindowInput::evaluate(window, scope, bindings)?);
            }
            let values = crate::eval::window_column(window, &inputs, bindings)?;
            let column: Rc<str> = Rc::from(format!("w{slot}"));
            for (scope, value) in filtered.iter_mut().zip(values) {
                scope
                    .entries
                    .push((label.clone(), column.clone(), value, Collation::Binary));
            }
        }
    }

    let mut out: Vec<OutRow> = Vec::new();
    if aggregated {
        let mut groups: BTreeMap<Vec<Value>, Vec<Scope>> = BTreeMap::new();
        let mut group_key_bytes = 0;
        if group_by.is_empty() {
            groups.insert(Vec::new(), filtered);
        } else {
            // Move each filtered scope into its group instead of cloning it;
            // `filtered` is not used afterwards in the aggregated branch.
            for s in filtered {
                let mut key = Vec::with_capacity(group_by.len());
                for g in &group_by {
                    let value = eval_expr_bound(g, &s, None, bindings)?;
                    key.push(crate::eval::expression_collation(g, &s).normalize(value));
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
            if let Some(having) = &having {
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

    if !order_by.is_empty() {
        // Full sorting avoids heap overhead when the entire output fits.
        let retain = limit
            .map(|limit| offset.saturating_add(limit))
            .filter(|&retain| retain < out.len());
        let mut order_key_bytes = 0;
        let keyed = out.into_iter().map(|r| -> Result<_> {
            let mut keys = Vec::with_capacity(order_by.len());
            for (index, ob) in order_by.iter().enumerate() {
                let expr = if order_exprs.is_empty() {
                    &ob.expr
                } else {
                    &order_exprs[index]
                };
                keys.push(order_value(expr, &r, &names, bindings)?);
            }
            execution.charge_bytes(&mut order_key_bytes, row_bytes(&keys), "order key")?;
            Ok((keys, r))
        });
        let ordered = ordered_limit(
            keyed,
            |a, b| {
                for (i, ob) in order_by.iter().enumerate() {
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
            let collation = crate::eval::expression_collation(expr, &row.scope);
            return Ok(collation.normalize(row.values[pos].clone()));
        }
    }
    let value = eval_expr_bound(expr, &row.scope, row.group.as_deref(), bindings)?;
    Ok(crate::eval::expression_collation(expr, &row.scope).normalize(value))
}

fn plan_projections<'a>(
    items: &'a [SelectItem],
    layout: &[(String, String, Collation)],
) -> Result<Vec<Proj<'a>>> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Star => {
                for (t, c, _) in layout {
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
                for (lt, c, _) in layout {
                    if crate::eval::table_label_matches(lt, t) {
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

pub(crate) fn expr_name(expr: &Expr) -> String {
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
pub(crate) fn column_names(label: &str, columns: &[ColumnDef]) -> Vec<ColumnName> {
    let label: Rc<str> = Rc::from(label);
    columns
        .iter()
        .map(|c| {
            (
                label.clone(),
                Rc::from(c.name.as_str()),
                c.collation.unwrap_or_default(),
            )
        })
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
    base_names: &[ColumnName],
    right_columns: &[ColumnDef],
) -> Option<(Vec<usize>, Vec<usize>)> {
    let on = on?;
    if base_names.iter().any(|(_, _, c)| !c.is_binary())
        || right_columns
            .iter()
            .any(|c| !c.collation.unwrap_or_default().is_binary())
    {
        return None;
    }
    let mut left_keys = Vec::new();
    let mut right_keys = Vec::new();
    let mut ok = true;
    // Collect key pairs from an AND-chain of equality predicates.
    fn collect(
        expr: &Expr,
        left_label: &str,
        right_label: &str,
        base_names: &[ColumnName],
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

fn resolve_left_join_col(expr: &Expr, label: &str, columns: &[ColumnName]) -> Option<usize> {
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
    for (i, (_, c, _)) in columns.iter().enumerate() {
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

pub(crate) fn scope_from_row(names: &[ColumnName], row: &Row) -> Scope {
    Scope {
        entries: names
            .iter()
            .zip(row)
            .map(|((t, c, collation), v)| (t.clone(), c.clone(), v.clone(), *collation))
            .collect(),
    }
}

fn null_scope(layout: &[(String, String, Collation)]) -> Scope {
    Scope {
        entries: layout
            .iter()
            .map(|(t, c, collation)| {
                (
                    Rc::from(t.as_str()),
                    Rc::from(c.as_str()),
                    Value::Null,
                    *collation,
                )
            })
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
        if tr.arguments.is_none() && tr.joins.is_empty() {
            let table = crate::query::table(cat, bindings, &tr.name)?;
            let label = crate::query::table_label(&tr.name, &tr.alias);
            if let Some(positions) = lookup_index(cat, table, &label, where_clause, bindings) {
                return build_source(cat, from, Some(&positions), bindings, budget);
            }
        }
    }
    build_source(cat, from, None, bindings, budget)
}

/// Candidate rows for an equality prefix and optional bounds on the following
/// key component. Composite indexes keep remaining columns after the prefix.
fn index_prefix_positions(
    index: &crate::catalog::IndexDef,
    key: &[Value],
    lower: Option<&(Value, bool)>,
    upper: Option<&(Value, bool)>,
) -> Vec<usize> {
    let mut positions = Vec::new();
    let range = (Bound::Included(key.to_vec()), Bound::Unbounded);
    for (stored, matches) in index.map.range(range) {
        if stored.len() < key.len() || &stored[..key.len()] != key {
            break;
        }
        if lower.is_some() || upper.is_some() {
            let component = &stored[key.len()];
            if let Some((bound, inclusive)) = lower {
                let order = component.cmp(bound);
                if order == Ordering::Less || (order == Ordering::Equal && !*inclusive) {
                    continue;
                }
            }
            if let Some((bound, inclusive)) = upper {
                let order = component.cmp(bound);
                if order == Ordering::Greater || (order == Ordering::Equal && !*inclusive) {
                    continue;
                }
            }
        }
        positions.extend(matches.iter().copied());
    }
    positions
}

/// Candidate lookup only: callers always evaluate the complete predicate.
pub(crate) fn lookup_index(
    cat: &Catalog,
    table: &Table,
    label: &str,
    where_clause: &Option<Expr>,
    bindings: &Bindings<'_>,
) -> Option<Vec<usize>> {
    let predicate = where_clause.as_ref()?;
    let stats = cat.stats.get(&table.name.to_ascii_lowercase());
    let plan = crate::v2::plan::plan_table_indexes(
        table,
        &[label.to_string()],
        true,
        Some(predicate),
        bindings,
        stats,
    );
    let safe = |index: &crate::catalog::IndexDef| {
        index
            .where_clause
            .as_ref()
            .is_none_or(|where_clause| crate::index::predicate_implies(predicate, where_clause))
    };
    positions_for_plan(table, &plan, &safe)
}

fn positions_for_plan(
    table: &Table,
    plan: &crate::v2::plan::AccessPlan,
    safe: &dyn Fn(&crate::catalog::IndexDef) -> bool,
) -> Option<Vec<usize>> {
    match plan {
        crate::v2::plan::AccessPlan::Scan => None,
        crate::v2::plan::AccessPlan::Probe {
            position,
            columns,
            key,
        } => {
            if let Some(index) = table.indexes.values().nth(*position) {
                if index.columns.len() >= columns.len()
                    && index.columns[..columns.len()]
                        .iter()
                        .zip(columns)
                        .all(|(left, right)| left.eq_ignore_ascii_case(right))
                    && safe(index)
                {
                    let mut positions = index_prefix_positions(index, key, None, None);
                    positions.sort_unstable();
                    positions.dedup();
                    return Some(positions);
                }
            }
            None
        }
        crate::v2::plan::AccessPlan::Range {
            position,
            columns,
            key,
            range_column,
            lower,
            upper,
        } => {
            if let Some(index) = table.indexes.values().nth(*position) {
                if index.columns.len() > columns.len()
                    && index.columns[..columns.len()]
                        .iter()
                        .zip(columns)
                        .all(|(left, right)| left.eq_ignore_ascii_case(right))
                    && index.columns[columns.len()].eq_ignore_ascii_case(range_column)
                    && safe(index)
                {
                    let mut positions =
                        index_prefix_positions(index, key, lower.as_ref(), upper.as_ref());
                    positions.sort_unstable();
                    positions.dedup();
                    return Some(positions);
                }
            }
            None
        }
        crate::v2::plan::AccessPlan::Union { branches } => {
            let mut out = Vec::new();
            for branch in branches {
                let mut positions = positions_for_plan(table, branch, safe)?;
                out.append(&mut positions);
            }
            out.sort_unstable();
            out.dedup();
            Some(out)
        }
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
    let base = crate::query::source_table(cat, bindings, &tr.name, tr.arguments.as_deref())?;
    let candidate_count = positions.map_or(base.rows.len(), |positions| {
        positions.iter().filter(|&&i| i < base.rows.len()).count()
    });
    budget.check_rows(candidate_count)?;
    let base_label = crate::query::table_label(&tr.name, &tr.alias);
    let mut layout: Vec<(String, String, Collation)> = base
        .columns
        .iter()
        .map(|c| {
            (
                base_label.clone(),
                c.name.clone(),
                c.collation.unwrap_or_default(),
            )
        })
        .collect();
    let base_names = column_names(&base_label, &base.columns);
    let mut scopes: Vec<Scope> = Vec::with_capacity(candidate_count);
    let mut scope_bytes: Vec<usize> = Vec::with_capacity(candidate_count);
    let mut used = 0usize;
    {
        // Charge each candidate row before its scope is built, in one pass.
        let mut push = |row: &Row| -> Result<()> {
            bindings.step(1)?;
            budget.check_row_push(scopes.len())?;
            let bytes = row_bytes(row);
            budget.charge_bytes(&mut used, bytes)?;
            scope_bytes.push(bytes);
            scopes.push(scope_from_row(&base_names, row));
            Ok(())
        };
        if let Some(args) = tr.arguments.as_deref() {
            for row in crate::json::table::rows(&tr.name, args, &Scope::default(), bindings)? {
                push(&row?.1)?;
            }
        } else if let Some(positions) = positions {
            for &i in positions {
                if let Some(row) = base.rows.get(i) {
                    push(row)?;
                }
            }
        } else {
            for row in &base.rows {
                push(row)?;
            }
        }
    }

    for join in &tr.joins {
        let right =
            crate::query::source_table(cat, bindings, &join.table, join.arguments.as_deref())?;
        let rlabel = crate::query::table_label(&join.table, &join.alias);
        let left_scope = Scope {
            entries: layout
                .iter()
                .map(|(t, c, collation)| {
                    (
                        Rc::from(t.as_str()),
                        Rc::from(c.as_str()),
                        Value::Null,
                        *collation,
                    )
                })
                .collect(),
        };
        let on = validate::join_condition(join, &left_scope, right, &rlabel)?;
        for c in &right.columns {
            layout.push((
                rlabel.clone(),
                c.name.clone(),
                c.collation.unwrap_or_default(),
            ));
        }
        if scopes.is_empty() {
            continue;
        }
        let rlabel: Rc<str> = Rc::from(rlabel.as_str());
        let right_names = column_names(&rlabel, &right.columns);
        let right_bytes: Vec<usize> = right.rows.iter().map(row_bytes).collect();
        let left_label = crate::query::table_label(&tr.name, &tr.alias);
        let equi = if join.arguments.is_some() {
            None
        } else {
            equi_join_keys(
                on.as_ref(),
                &left_label,
                &rlabel,
                &base_names,
                &right.columns,
            )
        };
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
                            for ((_, name, collation), v) in right_names.iter().zip(rrow.iter()) {
                                combined.entries.push((
                                    rlabel.clone(),
                                    name.clone(),
                                    v.clone(),
                                    *collation,
                                ));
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
                    for (_, name, collation) in &right_names {
                        combined.entries.push((
                            rlabel.clone(),
                            name.clone(),
                            Value::Null,
                            *collation,
                        ));
                    }
                    next_bytes.push(left_bytes);
                    next.push(combined);
                }
            }
        } else {
            // Nested-loop fallback (non-equi or unknown ON).
            for (left, &left_bytes) in scopes.iter().zip(&scope_bytes) {
                let mut matched = false;
                let mut consider = |rrow: &Row, rbytes: usize| -> Result<()> {
                    bindings.step(1)?;
                    budget.take_join_pair()?;
                    let mut combined = left.clone();
                    for ((_, name, collation), v) in right_names.iter().zip(rrow.iter()) {
                        combined.entries.push((
                            rlabel.clone(),
                            name.clone(),
                            v.clone(),
                            *collation,
                        ));
                    }
                    let keep = match &on {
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
                    Ok(())
                };
                if let Some(args) = join.arguments.as_deref() {
                    for item in crate::json::table::rows(&join.table, args, left, bindings)? {
                        let (_, row) = item?;
                        consider(&row, row_bytes(&row))?;
                    }
                } else {
                    for (row, &bytes) in right.rows.iter().zip(&right_bytes) {
                        consider(row, bytes)?;
                    }
                }
                if !matched && join.kind == JoinKind::Left {
                    budget.check_row_push(next.len())?;
                    budget.charge_bytes(&mut used, left_bytes)?;
                    let mut combined = left.clone();
                    for (_, name, collation) in &right_names {
                        combined.entries.push((
                            rlabel.clone(),
                            name.clone(),
                            Value::Null,
                            *collation,
                        ));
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
