//! Per-execution bindings, separate from immutable syntax and public row scopes.
use crate::ast::{Expr, SelectItem, Statement};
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
        let i = slot
            .checked_sub(1)
            .ok_or_else(|| Error::new("invalid parameter slot"))?;
        let value = match self {
            Self::Positional(v) => v.get(i),
            Self::Named(v) => v.get(i).and_then(|v| *v),
        };
        value.ok_or_else(|| Error::new(format!("unbound parameter slot {slot}")))
    }
}
pub(crate) fn preflight_expr(expr: &Expr, bindings: &Bindings<'_>) -> Result<()> {
    let mut stack = vec![(expr, 1)];
    while let Some((e, depth)) = stack.pop() {
        if depth > 128 {
            return Err(Error::new("expression exceeds depth limit"));
        }
        if let Expr::Parameter(p) = e {
            bindings.get(p.slot)?;
        }
        stack.extend(
            crate::validate::children(e)
                .into_iter()
                .map(|e| (e, depth + 1)),
        );
    }
    Ok(())
}
pub(crate) fn preflight(stmt: &Statement, bindings: &Bindings<'_>) -> Result<()> {
    let mut roots: Vec<&Expr> = Vec::new();
    match stmt {
        Statement::Insert { rows, .. } => roots.extend(rows.iter().flatten()),
        Statement::Update {
            assignments,
            where_clause,
            ..
        } => {
            roots.extend(assignments.iter().map(|(_, e)| e));
            roots.extend(where_clause);
        }
        Statement::Delete { where_clause, .. } => roots.extend(where_clause),
        Statement::Select(s) => {
            for item in &s.projections {
                if let SelectItem::Expr { expr, .. } = item {
                    roots.push(expr);
                }
            }
            if let Some(from) = &s.from {
                roots.extend(from.joins.iter().filter_map(|j| j.on.as_ref()));
            }
            roots.extend(&s.where_clause);
            roots.extend(&s.group_by);
            roots.extend(&s.having);
            roots.extend(s.order_by.iter().map(|o| &o.expr));
            roots.extend(&s.limit);
            roots.extend(&s.offset);
        }
        _ => {}
    }
    for e in roots {
        preflight_expr(e, bindings)?;
    }
    Ok(())
}
