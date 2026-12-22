//! Combine successive single-row statements on a private transaction root.
//! Every SQL check happens before adding a row. Materialize at each visibility
//! boundary, so snapshots never share mutable state with a later statement.
use super::*;

impl Transaction {
    pub(super) fn flush_inserts(&self) -> Result<()> {
        self.inserts
            .lock()
            .map_err(|_| Error::new(ErrorKind::NotCommitted, "insert buffer poisoned"))?
            .flush_shared(&self.rows)?;
        Ok(())
    }

    pub(super) fn stage_insert(
        &mut self,
        s: &Statement,
        b: &Bindings<'_>,
        options: &Options,
    ) -> Result<Option<i64>> {
        let Statement::Insert {
            table,
            columns,
            rows,
            or_conflict: None,
            on_conflict: None,
            returning,
        } = s
        else {
            return Ok(None);
        };
        let [exprs] = rows.as_slice() else {
            return Ok(None);
        };
        let catalog = &self.state.catalog;
        if self.recheck
            || !self.savepoints.is_empty()
            || !returning.is_empty()
            || table.contains('.')
            || !local_writes(catalog)
            || !exprs
                .iter()
                .all(|e| matches!(e, Expr::Parameter(_) | Expr::Literal(_)))
        {
            return Ok(None);
        }
        let name = table.to_ascii_lowercase();
        let Some(definition) = catalog.tables.get(&name) else {
            return Ok(None);
        };
        // One exact, binary integer key has no lossy or nullable components.
        // Expression, partial and composite indexes use the general writer.
        if definition.indexes.len() != 1
            || catalog
                .constraints
                .get(&name)
                .is_some_and(|v| !v.is_empty())
            || definition.columns.iter().any(|c| c.autoincrement)
        {
            return Ok(None);
        }
        let index = definition.indexes.values().next().expect("single index");
        let [key] = index.keys.as_slice() else {
            return Ok(None);
        };
        let Expr::Column {
            table: None,
            name: column,
        } = &key.expr
        else {
            return Ok(None);
        };
        let Some(pk) = definition.column_index(column) else {
            return Ok(None);
        };
        let col = &definition.columns[pk];
        if !index.unique
            || index.where_clause.is_some()
            || !key.collation.is_binary()
            || !col.primary_key
            || col.data_type != crate::value::DataType::Integer
            || !col.collation.unwrap_or_default().is_binary()
            || self.rows.get(&layout_marker())?.as_deref() != Some(INDEX_LAYOUT)
        {
            return Ok(None);
        }
        let tid = table_id(&self.state, &name)?;
        let positions = insert_positions(definition, columns)?;
        let row = insert_values(definition, &positions, exprs, b)?;
        crate::conflict::check_row_in(catalog, definition, &row, b, false)?;
        let Value::Integer(rowid) = row[pk] else {
            return Err(sql_error("invalid INTEGER PRIMARY KEY").into());
        };
        let prefix = index_prefix(tid, 0, &row[pk..=pk]);
        let pending = self
            .inserts
            .get_mut()
            .map_err(|_| Error::new(ErrorKind::NotCommitted, "insert buffer poisoned"))?;
        pending.ensure_valid()?;
        let duplicate = if pending.contains_prefix(&prefix) {
            true
        } else {
            let mut end = prefix.clone();
            end.extend([number(u64::MAX), Value::Null]);
            self.rows
                .scan(Some(prefix.clone()), Some(end))
                .next()
                .transpose()?
                .is_some()
        };
        if duplicate {
            b.step(1)?;
            let keys = crate::conflict::unique_keys_in(catalog, definition, false)?;
            return Err(crate::conflict::unique_error(&keys[0]).into());
        }
        let mut next_row = self.state.next_row;
        let rid = RowId(next(&mut next_row)?);
        let encoded = encode_row(&row, options.pager_options.max_value_bytes)?;
        let mut index = prefix;
        index.push(number(rid.0));
        b.step(0)?;
        // Fixed-width keys always fit. A physical flush failure fences the
        // private pager, and cannot publish either part of a row.
        pending.put(&mut self.rows, row_key(tid, rid), encoded)?;
        pending.put(&mut self.rows, index, Vec::new())?;
        self.state.next_row = next_row;
        if !catalog.stats.is_empty() {
            self.state.catalog.invalidate_stats_for_dml(table);
            super::super::write_batch::sync_stats(&self.state.catalog, &mut self.state.metadata);
        }
        Ok(Some(rowid))
    }
}

pub(super) fn insert_positions(table: &Table, columns: &[String]) -> crate::Result<Vec<usize>> {
    if columns.is_empty() {
        return Ok((0..table.columns.len()).collect());
    }
    let positions = resolve_columns(&table.columns, columns)?;
    if positions
        .iter()
        .enumerate()
        .any(|(i, p)| positions[..i].contains(p))
    {
        return Err(sql_error("duplicate INSERT target column"));
    }
    Ok(positions)
}

pub(super) fn insert_values(
    table: &Table,
    positions: &[usize],
    exprs: &[Expr],
    b: &Bindings<'_>,
) -> crate::Result<Row> {
    b.step(1)?;
    if exprs.len() != positions.len() {
        return Err(sql_error("INSERT column/value count mismatch"));
    }
    let mut row = table
        .columns
        .iter()
        .map(|c| c.default.clone().unwrap_or(Value::Null))
        .collect::<Row>();
    let scope = crate::eval::Scope::default();
    for (&i, e) in positions.iter().zip(exprs) {
        crate::validate::expression(e, &scope, false, b)?;
        row[i] = eval_expr_bound(e, &scope, None, b)?.coerce_to(table.columns[i].data_type)?;
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_flush_fences_all_further_reads_and_writes_until_rollback() {
        let scratch = TemporaryStore::new().unwrap();
        let mut db = Database::open(&scratch.0).unwrap();
        db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY); BEGIN; INSERT INTO t VALUES(1)")
            .unwrap();
        db.shared
            .lock()
            .unwrap()
            .store
            .set_page_observer(Some(Arc::new(|barrier| {
                if barrier == crate::storage::pager::PagerBarrier::BeforePageWrite {
                    Err(std::io::Error::other("injected failure"))
                } else {
                    Ok(())
                }
            })))
            .unwrap();
        assert!(db.snapshot().is_err());
        assert!(
            db.snapshot().is_err(),
            "a failed flush must not expose a stale private root"
        );
        assert!(db.execute_batch("INSERT INTO t VALUES(2)").is_err());
        assert!(db.commit().is_err());
        db.rollback().unwrap();
        drop(db);
        let db = Database::open(&scratch.0).unwrap();
        assert_eq!(db.query("SELECT id FROM t").unwrap().count(), 0);
    }
}
