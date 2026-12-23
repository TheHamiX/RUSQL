//! Per-execution bindings, separate from immutable syntax and public row scopes.
use crate::ast::{Expr, Select, SelectItem, Statement};
use crate::{Error, Result, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub(crate) struct ParameterMetadata {
    pub names: Vec<Option<String>>,
    used: Vec<bool>,
    indices: BTreeMap<String, usize>,
}
impl ParameterMetadata {
    pub fn allocate(&mut self, spelling: &str) -> Result<usize> {
        let named = !spelling.starts_with('?');
        if named {
            if let Some(slot) = self.indices.get(spelling) {
                return Ok(*slot);
            }
        }
        let slot = if spelling.len() > 1 && !named {
            spelling[1..]
                .parse::<usize>()
                .map_err(|_| Error::new("parameter slot out of range"))?
        } else {
            self.names.len() + 1
        };
        if !(1..=32766).contains(&slot) {
            return Err(Error::new("parameter slot must be between 1 and 32766"));
        }
        if slot > self.names.len() {
            self.names.resize(slot, None);
            self.used.resize(slot, false);
        }
        self.used[slot - 1] = true;
        if named {
            self.names[slot - 1] = Some(spelling.into());
            self.indices.insert(spelling.into(), slot);
        }
        Ok(slot)
    }
    pub fn index(&self, name: &str) -> Option<usize> {
        self.indices.get(name).copied()
    }
}
pub(crate) enum Bindings<'a> {
    Positional(&'a [Value]),
    Named(Vec<Option<&'a Value>>),
    Controlled {
        bindings: &'a Bindings<'a>,
        control: &'a crate::execution::ExecutionControl,
    },
    Query {
        bindings: &'a Bindings<'a>,
        context: &'a crate::query::Context<'a>,
    },
    Disk {
        bindings: &'a Bindings<'a>,
        context: &'a crate::v2::disk_query::Context<'a>,
    },
    DiskGroup {
        bindings: &'a Bindings<'a>,
        group: &'a crate::v2::disk_query::Group<'a>,
    },
    /// Strip a disk query context while delegating parameters and controls.
    Resident {
        bindings: &'a Bindings<'a>,
    },
}
impl<'a> Bindings<'a> {
    pub fn empty() -> Self {
        Self::Positional(&[])
    }
    pub fn positional(meta: &ParameterMetadata, values: &'a [Value]) -> Result<Self> {
        if values.len() != meta.names.len() {
            return Err(Error::new(format!(
                "expected {} parameters, got {}",
                meta.names.len(),
                values.len()
            )));
        }
        Ok(Self::Positional(values))
    }
    pub fn named(meta: &ParameterMetadata, values: &'a [(&str, Value)]) -> Result<Self> {
        if meta
            .used
            .iter()
            .zip(&meta.names)
            .any(|(used, name)| *used && name.is_none())
        {
            return Err(Error::new(
                "unnamed parameters require positional execution",
            ));
        }
        let mut slots = vec![None; meta.names.len()];
        for (name, value) in values {
            let slot = meta
                .index(name)
                .ok_or_else(|| Error::new(format!("unknown parameter: {name}")))?;
            if slots[slot - 1].replace(value).is_some() {
                return Err(Error::new(format!("duplicate parameter: {name}")));
            }
        }
        if meta
            .used
            .iter()
            .zip(&slots)
            .any(|(used, v)| *used && v.is_none())
        {
            return Err(Error::new("missing named parameter"));
        }
        Ok(Self::Named(slots))
    }
    pub fn get(&self, slot: usize) -> Result<&Value> {
        if let Self::Controlled { bindings, .. }
        | Self::Query { bindings, .. }
        | Self::Disk { bindings, .. }
        | Self::DiskGroup { bindings, .. }
        | Self::Resident { bindings } = self
        {
            return bindings.get(slot);
        }
        let i = slot
            .checked_sub(1)
            .ok_or_else(|| Error::new("invalid parameter slot"))?;
        let value = match self {
            Self::Positional(v) => v.get(i),
            Self::Named(v) => v.get(i).and_then(|v| *v),
            Self::Controlled { .. }
            | Self::Query { .. }
            | Self::Disk { .. }
            | Self::DiskGroup { .. }
            | Self::Resident { .. } => unreachable!(),
        };
        value.ok_or_else(|| Error::new(format!("unbound parameter slot {slot}")))
    }

    pub(crate) fn step(&self, count: u64) -> Result<()> {
        match self {
            Self::Controlled { control, .. } => control.step(count),
            Self::Query { bindings, .. }
            | Self::Disk { bindings, .. }
            | Self::DiskGroup { bindings, .. }
            | Self::Resident { bindings } => bindings.step(count),
            _ => Ok(()),
        }
    }

    fn control(&self) -> Option<&crate::execution::ExecutionControl> {
        match self {
            Self::Controlled { control, .. } => Some(control),
            Self::Query { bindings, .. }
            | Self::Disk { bindings, .. }
            | Self::DiskGroup { bindings, .. }
            | Self::Resident { bindings } => bindings.control(),
            _ => None,
        }
    }

    pub(crate) fn flag_partial_statement(&self) {
        if let Some(control) = self.control() {
            control.flag_partial_statement();
        }
    }

    pub(crate) fn partial_statement(&self) -> bool {
        self.control()
            .is_some_and(|control| control.partial_statement())
    }

    pub(crate) fn flag_rollback_transaction(&self) {
        if let Some(control) = self.control() {
            control.flag_rollback_transaction();
        }
    }

    pub(crate) fn rollback_transaction(&self) -> bool {
        self.control()
            .is_some_and(|control| control.rollback_transaction())
    }

    pub(crate) fn execution_limits(&self) -> crate::ExecutionLimits {
        match self {
            Self::Controlled { control, .. } => control.limits,
            Self::Query { bindings, .. }
            | Self::Disk { bindings, .. }
            | Self::DiskGroup { bindings, .. }
            | Self::Resident { bindings } => bindings.execution_limits(),
            _ => crate::ExecutionLimits::default(),
        }
    }

    pub(crate) fn query_context(&self) -> Option<&crate::query::Context<'a>> {
        match self {
            Self::Query { context, .. } => Some(context),
            Self::Controlled { bindings, .. }
            | Self::Disk { bindings, .. }
            | Self::DiskGroup { bindings, .. }
            | Self::Resident { bindings } => bindings.query_context(),
            _ => None,
        }
    }

    pub(crate) fn defer_constraints(&self) -> bool {
        match self {
            Self::Controlled { control, .. } => control.defer_constraints,
            Self::Query { bindings, .. }
            | Self::Disk { bindings, .. }
            | Self::DiskGroup { bindings, .. }
            | Self::Resident { bindings } => bindings.defer_constraints(),
            _ => false,
        }
    }

    pub(crate) fn disk_context(&self) -> Option<&crate::v2::disk_query::Context<'a>> {
        match self {
            Self::Disk { context, .. } => Some(context),
            Self::Controlled { bindings, .. }
            | Self::Query { bindings, .. }
            | Self::DiskGroup { bindings, .. } => bindings.disk_context(),
            Self::Resident { .. } => None,
            _ => None,
        }
    }
    pub(crate) fn disk_group(&self) -> Option<&crate::v2::disk_query::Group<'a>> {
        match self {
            Self::DiskGroup { group, .. } => Some(group),
            Self::Controlled { bindings, .. }
            | Self::Query { bindings, .. }
            | Self::Disk { bindings, .. } => bindings.disk_group(),
            Self::Resident { .. } => None,
            _ => None,
        }
    }
    pub(crate) fn cancellation_token(&self) -> crate::CancellationToken {
        match self {
            Self::Controlled { control, .. } => control.cancellation(),
            Self::Query { bindings, .. }
            | Self::Disk { bindings, .. }
            | Self::DiskGroup { bindings, .. }
            | Self::Resident { bindings } => bindings.cancellation_token(),
            _ => crate::CancellationToken::new(),
        }
    }
    pub(crate) fn pragma_settings(&self) -> crate::execution::PragmaSettings {
        if let Some(control) = self.control() {
            return control.pragmas();
        }
        match self {
            Self::Query { bindings, .. }
            | Self::Disk { bindings, .. }
            | Self::DiskGroup { bindings, .. }
            | Self::Resident { bindings } => bindings.pragma_settings(),
            _ => crate::execution::PragmaSettings::default(),
        }
    }
    pub(crate) fn foreign_keys(&self) -> bool {
        self.pragma_settings().foreign_keys
    }
    pub(crate) fn case_sensitive_like(&self) -> bool {
        self.pragma_settings().case_sensitive_like
    }
    pub(crate) fn set_foreign_keys(&self, value: bool) {
        if let Some(control) = self.control() {
            let mut settings = control.pragmas();
            settings.foreign_keys = value;
            control.set_pragmas(settings);
        }
    }
    pub(crate) fn set_case_sensitive_like(&self, value: bool) {
        if let Some(control) = self.control() {
            let mut settings = control.pragmas();
            settings.case_sensitive_like = value;
            control.set_pragmas(settings);
        }
    }
    pub(crate) fn set_busy_timeout_ms(&self, value: u64) {
        if let Some(control) = self.control() {
            let mut settings = control.pragmas();
            settings.busy_timeout_ms = value;
            control.set_pragmas(settings);
        }
    }
}
pub(crate) fn preflight_expr(expr: &Expr, bindings: &Bindings<'_>) -> Result<()> {
    preflight_nodes(vec![(Node::Expr(expr), 1)], bindings)
}
pub(crate) fn preflight(stmt: &Statement, bindings: &Bindings<'_>) -> Result<()> {
    preflight_nodes(vec![(Node::Statement(stmt), 0)], bindings)
}

enum Node<'a> {
    Expr(&'a Expr),
    Statement(&'a Statement),
}

fn preflight_nodes(mut stack: Vec<(Node<'_>, usize)>, bindings: &Bindings<'_>) -> Result<()> {
    while let Some((node, depth)) = stack.pop() {
        if depth > 128 {
            return Err(Error::new("query/expression exceeds depth limit"));
        }
        match node {
            Node::Expr(expr) => {
                if let Expr::Parameter(parameter) = expr {
                    bindings.get(parameter.slot)?;
                }
                match expr {
                    Expr::ScalarSubquery(query)
                    | Expr::Exists(query)
                    | Expr::InSubquery { query, .. } => {
                        stack.push((Node::Statement(query), depth + 1))
                    }
                    _ => {}
                }
                stack.extend(
                    crate::validate::children(expr)
                        .into_iter()
                        .map(|child| (Node::Expr(child), depth + 1)),
                );
            }
            Node::Statement(stmt) => {
                let mut roots = Vec::new();
                statement_roots(stmt, &mut roots);
                stack.extend(roots.into_iter().map(|root| (Node::Expr(root), depth + 1)));
                if let Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } =
                    stmt
                {
                    stack.push((Node::Statement(body), depth + 1));
                    stack.extend(
                        ctes.iter()
                            .map(|cte| (Node::Statement(&cte.query), depth + 1)),
                    );
                }
                if let Statement::InsertSelect { query, .. } = stmt {
                    stack.push((Node::Statement(query), depth + 1));
                }
                if let Statement::CreateTableAs { query, .. } = stmt {
                    stack.push((Node::Statement(query), depth + 1));
                }
                if let Statement::Derived(query) = stmt {
                    stack.push((Node::Statement(query), depth + 1));
                }
                if let Statement::Explain { statement, .. } = stmt {
                    stack.push((Node::Statement(statement), depth + 1));
                }
            }
        }
    }
    Ok(())
}

fn conflict_roots<'a>(on_conflict: &'a Option<crate::ast::OnConflict>, roots: &mut Vec<&'a Expr>) {
    if let Some(crate::ast::OnConflict {
        action:
            crate::ast::OnConflictAction::Update {
                assignments,
                where_clause,
            },
        ..
    }) = on_conflict
    {
        roots.extend(assignments.iter().map(|(_, expr)| expr));
        roots.extend(where_clause);
    }
}

fn returning_roots<'a>(items: &'a [SelectItem], roots: &mut Vec<&'a Expr>) {
    for item in items {
        if let SelectItem::Expr { expr, .. } = item {
            roots.push(expr);
        }
    }
}

pub(crate) fn statement_roots<'a>(stmt: &'a Statement, roots: &mut Vec<&'a Expr>) {
    match stmt {
        Statement::Insert {
            rows,
            on_conflict,
            returning,
            ..
        } => {
            roots.extend(rows.iter().flatten());
            conflict_roots(on_conflict, roots);
            returning_roots(returning, roots);
        }
        Statement::InsertSelect {
            on_conflict,
            returning,
            ..
        } => {
            conflict_roots(on_conflict, roots);
            returning_roots(returning, roots);
        }
        Statement::Update {
            assignments,
            from,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
            ..
        } => {
            roots.extend(assignments.iter().map(|(_, e)| e));
            if let Some(from) = from {
                source_roots(from, roots);
            }
            roots.extend(where_clause);
            roots.extend(order_by.iter().map(|o| &o.expr));
            roots.extend(limit);
            roots.extend(offset);
            returning_roots(returning, roots);
        }
        Statement::Delete {
            where_clause,
            order_by,
            limit,
            offset,
            returning,
            ..
        } => {
            roots.extend(where_clause);
            roots.extend(order_by.iter().map(|o| &o.expr));
            roots.extend(limit);
            roots.extend(offset);
            returning_roots(returning, roots);
        }
        Statement::Values {
            rows,
            order_by,
            limit,
            offset,
        } => {
            roots.extend(rows.iter().flatten());
            roots.extend(order_by.iter().map(|o| &o.expr));
            roots.extend(limit);
            roots.extend(offset);
        }
        Statement::CreateIndex {
            keys, where_clause, ..
        } => {
            roots.extend(keys);
            roots.extend(where_clause);
        }
        Statement::Select(s) => select_roots(s, roots),
        Statement::CompoundSelect(s) => {
            for operand in &s.operands {
                select_roots(operand, roots);
            }
            roots.extend(s.order_by.iter().map(|o| &o.expr));
            roots.extend(&s.limit);
            roots.extend(&s.offset);
        }
        _ => {}
    }
}

fn source_roots<'a>(from: &'a crate::ast::TableRef, roots: &mut Vec<&'a Expr>) {
    roots.extend(from.arguments.iter().flatten());
    for join in &from.joins {
        roots.extend(join.arguments.iter().flatten());
        roots.extend(&join.on);
    }
}

fn select_roots<'a>(select: &'a Select, roots: &mut Vec<&'a Expr>) {
    for item in &select.projections {
        if let SelectItem::Expr { expr, .. } = item {
            roots.push(expr);
        }
    }
    if let Some(from) = &select.from {
        source_roots(from, roots);
    }
    roots.extend(&select.where_clause);
    roots.extend(&select.group_by);
    roots.extend(&select.having);
    roots.extend(select.order_by.iter().map(|order| &order.expr));
    roots.extend(&select.limit);
    roots.extend(&select.offset);
}
