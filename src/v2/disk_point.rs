//! Resolve a narrow primary-key select on the current snapshot. Unsupported
//! shapes use the full binder and executor, including their diagnostics.
use super::*;

impl Snapshot {
    pub(super) fn point_select(
        &self,
        statement: &Statement,
        bindings: &Bindings<'_>,
    ) -> crate::Result<Option<disk_query::Output>> {
        let Statement::Select(select) = statement else {
            return Ok(None);
        };
        let Some(from) = &select.from else {
            return Ok(None);
        };
        if from.arguments.is_some()
            || !from.joins.is_empty()
            || from.name.contains('.')
            || select.distinct
            || !select.group_by.is_empty()
            || select.having.is_some()
            || !select.order_by.is_empty()
            || select.limit.is_some()
            || select.offset.is_some()
            || select.projections.is_empty()
        {
            return Ok(None);
        }
        let Some(Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        }) = &select.where_clause
        else {
            return Ok(None);
        };
        let (column, expr) = match (left.as_ref(), right.as_ref()) {
            (column @ Expr::Column { .. }, expr) | (expr, column @ Expr::Column { .. }) => {
                (column, expr)
            }
            _ => return Ok(None),
        };
        let key = match expr {
            Expr::Parameter(p) => bindings.get(p.slot)?,
            Expr::Literal(v) => v,
            _ => return Ok(None),
        };
        if !matches!(key, Value::Integer(_)) {
            return Ok(None);
        }
        let name = from.name.to_ascii_lowercase();
        let catalog = &self.state.catalog;
        if catalog.temp.tables.contains_key(&name) {
            return Ok(None);
        }
        let Some(table) = catalog.tables.get(&name) else {
            return Ok(None);
        };
        let label = from.alias.as_ref().unwrap_or(&from.name);
        let resolve = |expr: &Expr| match expr {
            Expr::Column {
                table: qualifier,
                name,
            } if qualifier
                .as_ref()
                .is_none_or(|q| q.eq_ignore_ascii_case(label)) =>
            {
                table.column_index(name)
            }
            _ => None,
        };
        let Some(pk) = resolve(column) else {
            return Ok(None);
        };
        let col = &table.columns[pk];
        if !col.primary_key
            || col.data_type != crate::value::DataType::Integer
            || !col.collation.unwrap_or_default().is_binary()
        {
            return Ok(None);
        }
        let Some(ordinal) = table.indexes.values().position(|index| {
            index.unique && index.where_clause.is_none() && index.keys.len() == 1 && index.keys[0].collation.is_binary()
                && matches!(&index.keys[0].expr, Expr::Column {table: None, name} if name.eq_ignore_ascii_case(&col.name))
        }) else { return Ok(None); };
        let mut positions = Vec::with_capacity(select.projections.len());
        let mut columns = Vec::with_capacity(select.projections.len());
        for item in &select.projections {
            let SelectItem::Expr { expr, alias } = item else {
                return Ok(None);
            };
            let Some(pos) = resolve(expr) else {
                return Ok(None);
            };
            positions.push(pos);
            columns.push(
                alias
                    .clone()
                    .unwrap_or_else(|| crate::exec::expr_name(expr)),
            );
        }
        if self.index_layout()? != IndexLayout::Current {
            return Ok(None);
        }
        let tid = self
            .state
            .identities
            .get(&name)
            .ok_or_else(|| sql_error("missing table identity"))?
            .id;
        let prefix = vec![
            Value::Integer(INDEX),
            number(tid.0),
            number(ordinal as u64),
            key.clone(),
        ];
        let mut upper = prefix.clone();
        upper.extend([number(u64::MAX), Value::Null]);
        let versioned = self.versioned()?;
        let sequence = self.pages.commit_seq();
        let mut entries = self.pages.scan(Some(prefix), Some(upper));
        let mut out =
            RelationBuilder::with_cancellation(self.spill, bindings.cancellation_token())?;
        let budget = crate::query_limits::QueryBudget::new(self.options.query_limits);
        let mut bytes = 0;
        let covering = positions.iter().all(|pos| *pos == pk);
        let mut count = 0usize;
        for item in &mut entries {
            let (entry, stored) = item.map_err(sql_error)?;
            if versioned && !super::versions::index_live(&stored, true, sequence)? {
                continue;
            }
            if entry.len() != 5 || entry[3] != *key {
                return Err(sql_error("invalid primary index entry"));
            }
            let rid = RowId(id(&entry[4])?);
            // One source candidate, one key comparison and the projected fields.
            bindings.step(2 + positions.len() as u64)?;
            budget.check_row_push(count)?;
            count += 1;
            let result = if covering {
                budget.charge_bytes(&mut bytes, key.payload_bytes())?;
                vec![entry[3].clone(); positions.len()]
            } else {
                let row =
                    get_row(self, tid, rid)?.ok_or_else(|| sql_error("dangling disk index"))?;
                if row.len() != table.columns.len() {
                    return Err(sql_error("invalid disk row width"));
                }
                budget.charge_bytes(&mut bytes, row.iter().map(Value::payload_bytes).sum())?;
                if row[pk] != *key {
                    continue;
                }
                positions.iter().map(|&pos| row[pos].clone()).collect()
            };
            out.push(&result)?;
        }
        Ok(Some(disk_query::Output {
            columns,
            rows: out.finish()?,
        }))
    }
}
